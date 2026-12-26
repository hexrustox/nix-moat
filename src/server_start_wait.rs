//! Wait for the server-start handshake while watching the moat container.

use std::ffi::OsStr;
use std::io;
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::failure::{CommandFailure, Detail, Failure, quote};
use crate::startup_handshake::{self, HandshakeOutcome, ReceiveError, STARTUP_SOCKET_PATH};

const CONTAINER_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Semantic event observed by the server-start wait loop.
#[derive(Debug)]
enum Event {
    /// A connection sent no handshake bytes.
    Ignored,
    /// The launcher reported a state message phrase.
    State { phrase: String },
    /// The server reported readiness.
    Ready,
    /// A connection delivered an invalid handshake with a safe reason.
    Invalid { reason: String },
    /// The container exited with the reported status.
    ContainerExited { status: i32 },
    /// One of the wait adapters failed.
    Failed(AdapterFailure),
}

/// Failure reported by one of the server-start wait adapters.
#[derive(Debug)]
enum AdapterFailure {
    /// Configuring a connection's read timeout failed.
    HandshakeConfigureTimeout(io::Error),
    /// Reading a handshake connection failed.
    HandshakeRead(io::Error),
    /// Configuring the listener failed.
    SocketConfigure(io::Error),
    /// Accepting a listener connection failed.
    SocketAccept(io::Error),
    /// Spawning `podman wait` failed.
    WaitSpawn(io::Error),
    /// Polling or collecting `podman wait` failed.
    WaitExit(io::Error),
    /// `podman wait` exited unsuccessfully.
    WaitCommand { status: ExitStatus, stderr: Vec<u8> },
    /// `podman wait` reported an unparsable container exit status.
    WaitInvalidStatus { status: String },
    /// Terminating `podman wait` failed.
    WaitTermination(io::Error),
}

/// Private seam between the wait loop and its event adapters.
trait EventSource {
    fn next_event(&mut self) -> Event;
    fn stop(&mut self) -> Result<(), AdapterFailure>;
}

/// Waits for the **server-start handshake** while watching `container` for exit.
///
/// Relays each launcher **State message** phrase to `relay_state` in observed
/// order. Readiness observed before container exit succeeds and stops both
/// adapters; container exit, invalid handshakes, and adapter failures preserve
/// their diagnostics.
///
/// # Errors
///
/// Returns a [`Failure`] when the container exits before readiness, a
/// handshake is invalid, or a socket or `podman wait` adapter fails.
pub fn wait_for_server_start(
    container: &str,
    listener: &UnixListener,
    mut relay_state: impl FnMut(&str),
) -> Result<(), Failure> {
    let mut source = ProductionEventSource::start(container, listener);
    run_wait(container, &mut source, &mut relay_state)
}

struct ProductionEventSource {
    receiver: Receiver<Event>,
    socket: SocketAdapter,
    exit: ExitAdapter,
}

impl ProductionEventSource {
    fn start(container: &str, listener: &UnixListener) -> Self {
        let (sender, receiver) = mpsc::channel();
        let exit = ExitAdapter::start(container, sender.clone());
        let socket = SocketAdapter::start(listener, sender);
        Self {
            receiver,
            socket,
            exit,
        }
    }
}

impl EventSource for ProductionEventSource {
    fn next_event(&mut self) -> Event {
        self.receiver.recv().unwrap_or_else(|_| {
            Event::Failed(AdapterFailure::WaitExit(io::Error::other(
                "startup wait adapters stopped without an event",
            )))
        })
    }

    fn stop(&mut self) -> Result<(), AdapterFailure> {
        self.socket.stop();
        self.exit.stop()
    }
}

struct ExitAdapter {
    stop: Arc<AtomicBool>,
    termination_error: Arc<Mutex<Option<io::Error>>>,
    worker: Option<JoinHandle<()>>,
}

impl ExitAdapter {
    fn start(container: &str, events: Sender<Event>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let termination_error = Arc::new(Mutex::new(None));
        let child = match Command::new("podman")
            .args([OsStr::new("wait"), OsStr::new(container)])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                let _ = events.send(Event::Failed(AdapterFailure::WaitSpawn(error)));
                return Self {
                    stop,
                    termination_error,
                    worker: None,
                };
            }
        };
        let worker_stop = Arc::clone(&stop);
        let worker_termination_error = Arc::clone(&termination_error);
        let worker = thread::spawn(move || {
            run_exit_adapter(child, &worker_stop, &worker_termination_error, &events);
        });
        Self {
            stop,
            termination_error,
            worker: Some(worker),
        }
    }

    fn stop(&mut self) -> Result<(), AdapterFailure> {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let termination_error = lock_mutex(&self.termination_error).take();
        match termination_error {
            Some(error) => Err(AdapterFailure::WaitTermination(error)),
            None => Ok(()),
        }
    }
}

fn run_exit_adapter(
    mut child: Child,
    stop: &AtomicBool,
    termination_error: &Mutex<Option<io::Error>>,
    events: &Sender<Event>,
) {
    loop {
        if stop.load(Ordering::Acquire) {
            record_termination(terminate_child(&mut child), termination_error);
            return;
        }
        match child.try_wait() {
            Ok(None) => thread::sleep(CONTAINER_WAIT_POLL_INTERVAL),
            Ok(Some(_)) => {
                let _ = events.send(finish_wait(child));
                return;
            }
            Err(error) => {
                record_termination(terminate_child(&mut child), termination_error);
                let _ = events.send(Event::Failed(AdapterFailure::WaitExit(error)));
                return;
            }
        }
    }
}

fn finish_wait(child: Child) -> Event {
    match child.wait_with_output() {
        Ok(output) => finish_wait_output(output),
        Err(error) => Event::Failed(AdapterFailure::WaitExit(error)),
    }
}

fn finish_wait_output(output: std::process::Output) -> Event {
    if !output.status.success() {
        return Event::Failed(AdapterFailure::WaitCommand {
            status: output.status,
            stderr: output.stderr,
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let status_text = stdout.trim();
    match status_text.parse::<i32>() {
        Ok(status) => Event::ContainerExited { status },
        Err(_) => Event::Failed(AdapterFailure::WaitInvalidStatus {
            status: status_text.to_owned(),
        }),
    }
}

fn terminate_child(child: &mut Child) -> io::Result<()> {
    let _ = child.kill();
    child.wait()?;
    Ok(())
}

fn record_termination(result: io::Result<()>, termination_error: &Mutex<Option<io::Error>>) {
    if let Err(error) = result {
        *lock_mutex(termination_error) = Some(error);
    }
}

struct SocketAdapter {
    stop: Arc<AtomicBool>,
    active: Arc<Mutex<Option<UnixStream>>>,
    worker: Option<JoinHandle<()>>,
}

impl SocketAdapter {
    fn start(listener: &UnixListener, events: Sender<Event>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let active = Arc::new(Mutex::new(None));
        let listener = match listener
            .set_nonblocking(true)
            .map_err(AdapterFailure::SocketConfigure)
            .and_then(|()| {
                listener
                    .try_clone()
                    .map_err(AdapterFailure::SocketConfigure)
            }) {
            Ok(listener) => listener,
            Err(failure) => {
                let _ = events.send(Event::Failed(failure));
                return Self {
                    stop,
                    active,
                    worker: None,
                };
            }
        };
        let worker_stop = Arc::clone(&stop);
        let worker_active = Arc::clone(&active);
        let worker = thread::spawn(move || {
            run_socket_adapter(&listener, &worker_stop, &worker_active, &events);
        });
        Self {
            stop,
            active,
            worker: Some(worker),
        }
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        shutdown_active(&self.active);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run_socket_adapter(
    listener: &UnixListener,
    stop: &AtomicBool,
    active: &Mutex<Option<UnixStream>>,
    events: &Sender<Event>,
) {
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                handle_connection(stream, stop, active, events);
                if stop.load(Ordering::Acquire) {
                    return;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(CONTAINER_WAIT_POLL_INTERVAL);
            }
            Err(error) => {
                let _ = events.send(Event::Failed(AdapterFailure::SocketAccept(error)));
                return;
            }
        }
    }
}

fn handle_connection(
    stream: UnixStream,
    stop: &AtomicBool,
    active: &Mutex<Option<UnixStream>>,
    events: &Sender<Event>,
) {
    *lock_mutex(active) = stream.try_clone().ok();
    if stop.load(Ordering::Acquire) {
        shutdown_active(active);
    }
    let (done_sender, done_receiver) = mpsc::channel();
    let reader_events = events.clone();
    let reader = thread::spawn(move || {
        let event = handshake_event(startup_handshake::receive(stream));
        let _ = reader_events.send(event);
        let _ = done_sender.send(());
    });
    let reader_completed = loop {
        match done_receiver.recv_timeout(CONTAINER_WAIT_POLL_INTERVAL) {
            Ok(()) => break true,
            Err(RecvTimeoutError::Timeout) => {
                if stop.load(Ordering::Acquire) {
                    shutdown_active(active);
                }
            }
            Err(RecvTimeoutError::Disconnected) => break false,
        }
    };
    let _ = reader.join();
    *lock_mutex(active) = None;
    if !reader_completed {
        let _ = events.send(Event::Failed(AdapterFailure::HandshakeRead(
            io::Error::other("startup handshake reader stopped without a result"),
        )));
    }
}

fn shutdown_active(active: &Mutex<Option<UnixStream>>) {
    let active = lock_mutex(active);
    if let Some(stream) = active.as_ref() {
        let _ = stream.shutdown(Shutdown::Both);
    }
}

fn handshake_event(result: Result<HandshakeOutcome, ReceiveError>) -> Event {
    match result {
        Ok(HandshakeOutcome::Ignored) => Event::Ignored,
        Ok(HandshakeOutcome::State { phrase }) => Event::State { phrase },
        Ok(HandshakeOutcome::Ready) => Event::Ready,
        Ok(HandshakeOutcome::Invalid { reason }) => Event::Invalid { reason },
        Err(ReceiveError::ConfigureTimeout(error)) => {
            Event::Failed(AdapterFailure::HandshakeConfigureTimeout(error))
        }
        Err(ReceiveError::Read(error)) => Event::Failed(AdapterFailure::HandshakeRead(error)),
    }
}

fn lock_mutex<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn run_wait(
    container: &str,
    source: &mut impl EventSource,
    relay_state: &mut impl FnMut(&str),
) -> Result<(), Failure> {
    let outcome = loop {
        match source.next_event() {
            Event::Ignored => {}
            Event::State { phrase } => relay_state(&phrase),
            Event::Ready => break Ok(()),
            Event::Invalid { reason } => {
                break Err(handshake_failure("verify").cause(Detail::new(reason)));
            }
            Event::ContainerExited { status } => {
                break Err(container_exit_failure(container, status));
            }
            Event::Failed(failure) => break Err(adapter_failure(failure)),
        }
    };
    let stop_result = source.stop();
    match (outcome, stop_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(failure)) => Err(adapter_failure(failure)),
        (Err(failure), _) => Err(failure),
    }
}

fn adapter_failure(failure: AdapterFailure) -> Failure {
    match failure {
        AdapterFailure::HandshakeConfigureTimeout(error) => {
            startup_socket_failure("prepare").cause(error)
        }
        AdapterFailure::HandshakeRead(error) => handshake_failure("read").cause(error),
        AdapterFailure::SocketConfigure(error) => startup_socket_failure("configure").cause(error),
        AdapterFailure::SocketAccept(error) => startup_socket_failure("accept").cause(error),
        AdapterFailure::WaitSpawn(error)
        | AdapterFailure::WaitExit(error)
        | AdapterFailure::WaitTermination(error) => wait_failure().cause(error),
        AdapterFailure::WaitCommand { status, stderr } => wait_failure()
            .cause(CommandFailure::new("podman", status))
            .stderr(stderr),
        AdapterFailure::WaitInvalidStatus { status } => wait_failure().cause(Detail::new(format!(
            "{} reported invalid container exit status {}",
            quote("podman"),
            quote(status)
        ))),
    }
}

fn startup_socket_failure(action: &str) -> Failure {
    Failure::cannot(
        action,
        format!("startup handshake socket {}", quote(STARTUP_SOCKET_PATH)),
    )
}

fn handshake_failure(action: &str) -> Failure {
    Failure::cannot(
        action,
        format!(
            "server-start handshake from socket {}",
            quote(STARTUP_SOCKET_PATH)
        ),
    )
}

fn wait_failure() -> Failure {
    Failure::cannot("wait", "for moat server")
}

fn container_exit_failure(container: &str, exit_status: i32) -> Failure {
    wait_failure()
        .cause(Detail::new(format!(
            "container {} exited with status {exit_status} before the server-start handshake",
            quote(container)
        )))
        .hint(format!(
            "inspect container logs with {}",
            quote(format!("podman logs {container}"))
        ))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::os::unix::process::ExitStatusExt;

    use super::*;

    const CONTAINER: &str = "nix-moat-app-0123456789ab";

    struct ScriptedEventSource {
        events: VecDeque<Event>,
        stop_failure: Option<AdapterFailure>,
        stop_calls: usize,
        socket_joined: bool,
        exit_joined: bool,
        exit_child_terminated: bool,
    }

    impl ScriptedEventSource {
        fn new(events: impl IntoIterator<Item = Event>) -> Self {
            Self {
                events: events.into_iter().collect(),
                stop_failure: None,
                stop_calls: 0,
                socket_joined: false,
                exit_joined: false,
                exit_child_terminated: false,
            }
        }

        fn with_stop_failure(mut self, failure: AdapterFailure) -> Self {
            self.stop_failure = Some(failure);
            self
        }

        fn remaining_events(&self) -> usize {
            self.events.len()
        }
    }

    impl EventSource for ScriptedEventSource {
        fn next_event(&mut self) -> Event {
            self.events
                .pop_front()
                .expect("scripted event source should have an event")
        }

        fn stop(&mut self) -> Result<(), AdapterFailure> {
            self.stop_calls += 1;
            self.socket_joined = true;
            self.exit_joined = true;
            self.exit_child_terminated = true;
            match self.stop_failure.take() {
                Some(failure) => Err(failure),
                None => Ok(()),
            }
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        phrases: Vec<String>,
    }

    impl RecordingSink {
        fn record(&mut self, phrase: &str) {
            self.phrases.push(phrase.to_owned());
        }
    }

    fn assert_stopped(source: &ScriptedEventSource, context: &str) {
        assert_eq!(
            source.stop_calls, 1,
            "{context}: expected stop and join called once; actual stop calls: {}",
            source.stop_calls
        );
        assert!(
            source.socket_joined,
            "{context}: expected socket adapter stopped and joined"
        );
        assert!(
            source.exit_joined,
            "{context}: expected exit adapter stopped and joined"
        );
        assert!(
            source.exit_child_terminated,
            "{context}: expected exit adapter child terminated and reaped"
        );
    }

    #[test]
    fn ready_before_container_exit_succeeds_and_terminates_exit_child() {
        let mut source =
            ScriptedEventSource::new([Event::Ready, Event::ContainerExited { status: 17 }]);
        let mut sink = RecordingSink::default();

        let result = run_wait(CONTAINER, &mut source, &mut |phrase| sink.record(phrase));

        assert!(
            result.is_ok(),
            "input: ready observed before container exit; expected: success; actual: {result:?}"
        );
        assert_eq!(
            source.remaining_events(),
            1,
            "input: ready before exit; expected: later exit event left unconsumed; actual remaining: {}",
            source.remaining_events()
        );
        assert_stopped(&source, "ready before container exit");
    }

    #[test]
    fn container_exit_before_readiness_fails_with_status_and_log_hint() {
        let mut source = ScriptedEventSource::new([Event::ContainerExited { status: 17 }]);
        let mut sink = RecordingSink::default();

        let failure = run_wait(CONTAINER, &mut source, &mut |phrase| sink.record(phrase))
            .expect_err("container exit before readiness must fail");

        assert_eq!(
            failure.to_string(),
            format!(
                "cannot wait for moat server: container '{CONTAINER}' exited with status 17 before the server-start handshake"
            ),
            "input: container exit status 17 before readiness; expected summary and cause; actual: {failure}"
        );
        assert_eq!(
            failure.render_cli("moat-ctl"),
            format!(
                "moat-ctl: cannot wait for moat server: container '{CONTAINER}' exited with status 17 before the server-start handshake\nmoat-ctl: hint: inspect container logs with 'podman logs {CONTAINER}'"
            ),
            "input: container exit status 17 before readiness; expected CLI diagnostic with logs hint"
        );
        assert_stopped(&source, "container exit before readiness");
    }

    #[test]
    fn ignored_probes_continue_until_readiness() {
        let mut source = ScriptedEventSource::new([Event::Ignored, Event::Ignored, Event::Ready]);
        let mut sink = RecordingSink::default();

        let result = run_wait(CONTAINER, &mut source, &mut |phrase| sink.record(phrase));

        assert!(
            result.is_ok(),
            "input: ignored probes then readiness; expected: success; actual: {result:?}"
        );
        assert!(
            sink.phrases.is_empty(),
            "input: ignored probes then readiness; expected: no relayed phrases; actual: {:?}",
            sink.phrases
        );
        assert_stopped(&source, "ignored probes");
    }

    #[test]
    fn relayed_state_messages_reach_sink_in_observed_order() {
        let mut source = ScriptedEventSource::new([
            Event::State {
                phrase: "generating moat devshell cache".to_owned(),
            },
            Event::Ignored,
            Event::State {
                phrase: "publishing moat devshell cache".to_owned(),
            },
            Event::State {
                phrase: "starting moat server".to_owned(),
            },
            Event::Ready,
        ]);
        let mut sink = RecordingSink::default();

        let result = run_wait(CONTAINER, &mut source, &mut |phrase| sink.record(phrase));

        assert!(
            result.is_ok(),
            "input: ordered states then readiness; expected: success; actual: {result:?}"
        );
        assert_eq!(
            sink.phrases,
            vec![
                "generating moat devshell cache".to_owned(),
                "publishing moat devshell cache".to_owned(),
                "starting moat server".to_owned(),
            ],
            "input: ordered launcher states; expected: exact observed order"
        );
        assert_stopped(&source, "relayed state messages");
    }

    #[test]
    fn invalid_handshake_fails_with_safe_reason_after_relayed_state() {
        let mut source = ScriptedEventSource::new([
            Event::State {
                phrase: "generating moat devshell cache".to_owned(),
            },
            Event::Invalid {
                reason: "unknown frame kind 0x03".to_owned(),
            },
            Event::Ready,
        ]);
        let mut sink = RecordingSink::default();

        let failure = run_wait(CONTAINER, &mut source, &mut |phrase| sink.record(phrase))
            .expect_err("invalid handshake must fail");

        assert_eq!(
            failure.to_string(),
            "cannot verify server-start handshake from socket '.nix-moat/startup.sock': unknown frame kind 0x03",
            "input: invalid handshake reason; expected summary and safe reason; actual: {failure}"
        );
        assert_eq!(
            sink.phrases,
            vec!["generating moat devshell cache".to_owned()],
            "input: state before invalid handshake; expected: relay observed before failure"
        );
        assert_eq!(
            source.remaining_events(),
            1,
            "input: invalid handshake before ready; expected: later ready event left unconsumed; actual remaining: {}",
            source.remaining_events()
        );
        assert_stopped(&source, "invalid handshake");
    }

    #[test]
    fn adapter_failures_map_to_expected_diagnostics() {
        let cases: Vec<(&str, AdapterFailure, &str)> = vec![
            (
                "handshake configure timeout",
                AdapterFailure::HandshakeConfigureTimeout(io::Error::other("timeout setup failed")),
                "cannot prepare startup handshake socket '.nix-moat/startup.sock': timeout setup failed",
            ),
            (
                "handshake read",
                AdapterFailure::HandshakeRead(io::Error::other("read failed")),
                "cannot read server-start handshake from socket '.nix-moat/startup.sock': read failed",
            ),
            (
                "socket configure",
                AdapterFailure::SocketConfigure(io::Error::other("configure failed")),
                "cannot configure startup handshake socket '.nix-moat/startup.sock': configure failed",
            ),
            (
                "socket accept",
                AdapterFailure::SocketAccept(io::Error::other("accept failed")),
                "cannot accept startup handshake socket '.nix-moat/startup.sock': accept failed",
            ),
            (
                "wait spawn",
                AdapterFailure::WaitSpawn(io::Error::other("spawn failed")),
                "cannot wait for moat server: spawn failed",
            ),
            (
                "wait exit",
                AdapterFailure::WaitExit(io::Error::other("exit failed")),
                "cannot wait for moat server: exit failed",
            ),
            (
                "wait termination",
                AdapterFailure::WaitTermination(io::Error::other("termination failed")),
                "cannot wait for moat server: termination failed",
            ),
            (
                "wait command",
                AdapterFailure::WaitCommand {
                    status: ExitStatus::from_raw(125 << 8),
                    stderr: b"Error: wait failed\n".to_vec(),
                },
                "cannot wait for moat server: 'podman' exited with status 125",
            ),
            (
                "wait invalid status",
                AdapterFailure::WaitInvalidStatus {
                    status: "not-a-status".to_owned(),
                },
                "cannot wait for moat server: 'podman' reported invalid container exit status 'not-a-status'",
            ),
        ];

        for (label, failure_event, expected_display) in cases {
            let mut source = ScriptedEventSource::new([Event::Failed(failure_event)]);
            let mut sink = RecordingSink::default();

            let failure = run_wait(CONTAINER, &mut source, &mut |phrase| sink.record(phrase))
                .expect_err(label);

            assert_eq!(
                failure.to_string(),
                expected_display,
                "input: {label} adapter failure; expected display: {expected_display:?}; actual: {failure}"
            );
            if label == "wait command" {
                assert_eq!(
                    failure.render_cli("moat-ctl"),
                    "moat-ctl: cannot wait for moat server: 'podman' exited with status 125\nError: wait failed\n",
                    "input: wait command failure; expected CLI diagnostic with captured stderr"
                );
            }
            assert_stopped(&source, label);
        }
    }

    #[test]
    fn exit_termination_failure_on_readiness_fails_with_wait_diagnostic() {
        let mut source = ScriptedEventSource::new([Event::Ready]).with_stop_failure(
            AdapterFailure::WaitTermination(io::Error::other("could not reap podman wait")),
        );
        let mut sink = RecordingSink::default();

        let failure = run_wait(CONTAINER, &mut source, &mut |phrase| sink.record(phrase))
            .expect_err("exit termination failure must fail the wait");

        assert_eq!(
            failure.to_string(),
            "cannot wait for moat server: could not reap podman wait",
            "input: termination failure after readiness; expected wait diagnostic; actual: {failure}"
        );
        assert_stopped(&source, "termination failure on readiness");
    }

    #[test]
    fn container_exit_wins_over_pending_handshake_failure_and_stops_adapters() {
        let mut source = ScriptedEventSource::new([
            Event::ContainerExited { status: 17 },
            Event::Invalid {
                reason: "timed out reading handshake frame".to_owned(),
            },
        ]);
        let mut sink = RecordingSink::default();

        let failure = run_wait(CONTAINER, &mut source, &mut |phrase| sink.record(phrase))
            .expect_err("container exit must win over a pending handshake failure");

        assert_eq!(
            failure.to_string(),
            format!(
                "cannot wait for moat server: container '{CONTAINER}' exited with status 17 before the server-start handshake"
            ),
            "input: container exit event before pending handshake failure; expected exit diagnostic; actual: {failure}"
        );
        assert_eq!(
            source.remaining_events(),
            1,
            "input: exit before pending handshake failure; expected later handshake failure left unconsumed; actual remaining: {}",
            source.remaining_events()
        );
        assert_stopped(&source, "container exit with pending handshake failure");
    }

    #[test]
    fn handshake_receive_failures_and_invalid_outcomes_map_to_expected_diagnostics() {
        let cases: Vec<(&str, Result<HandshakeOutcome, ReceiveError>, &str)> = vec![
            (
                "handshake configure timeout",
                Err(ReceiveError::ConfigureTimeout(io::Error::other(
                    "timeout setup failed",
                ))),
                "cannot prepare startup handshake socket '.nix-moat/startup.sock': timeout setup failed",
            ),
            (
                "handshake read",
                Err(ReceiveError::Read(io::Error::other("read failed"))),
                "cannot read server-start handshake from socket '.nix-moat/startup.sock': read failed",
            ),
            (
                "invalid handshake outcome",
                Ok(HandshakeOutcome::Invalid {
                    reason: "unknown frame kind 0x03".to_owned(),
                }),
                "cannot verify server-start handshake from socket '.nix-moat/startup.sock': unknown frame kind 0x03",
            ),
        ];

        for (label, receive_result, expected_display) in cases {
            let event = handshake_event(receive_result);
            let mut source = ScriptedEventSource::new([event]);
            let mut sink = RecordingSink::default();

            let failure = run_wait(CONTAINER, &mut source, &mut |phrase| sink.record(phrase))
                .expect_err(label);

            assert_eq!(
                failure.to_string(),
                expected_display,
                "input: {label}; expected display: {expected_display:?}; actual: {failure}"
            );
            assert_stopped(&source, label);
        }
    }

    #[test]
    fn podman_wait_output_parses_exit_status_and_maps_failures() {
        let wait_output = |status: i32, stdout: &[u8], stderr: &[u8]| {
            finish_wait_output(std::process::Output {
                status: ExitStatus::from_raw(status),
                stdout: stdout.to_vec(),
                stderr: stderr.to_vec(),
            })
        };
        let cases: Vec<(&str, Event, String)> = vec![
            (
                "numeric container exit status",
                wait_output(0, b"17\n", b""),
                format!(
                    "cannot wait for moat server: container '{CONTAINER}' exited with status 17 before the server-start handshake"
                ),
            ),
            (
                "invalid container exit status",
                wait_output(0, b" not-a-status \n", b""),
                "cannot wait for moat server: 'podman' reported invalid container exit status 'not-a-status'"
                    .to_owned(),
            ),
            (
                "podman wait command failure",
                wait_output(125 << 8, b"", b"Error: wait failed\n"),
                "cannot wait for moat server: 'podman' exited with status 125".to_owned(),
            ),
        ];

        for (label, event, expected_display) in cases {
            let mut source = ScriptedEventSource::new([event]);
            let mut sink = RecordingSink::default();

            let failure = run_wait(CONTAINER, &mut source, &mut |phrase| sink.record(phrase))
                .expect_err(label);

            assert_eq!(
                failure.to_string(),
                expected_display.as_str(),
                "input: {label}; expected display: {expected_display:?}; actual: {failure}"
            );
            if label == "podman wait command failure" {
                assert_eq!(
                    failure.render_cli("moat-ctl"),
                    "moat-ctl: cannot wait for moat server: 'podman' exited with status 125\nError: wait failed\n",
                    "input: podman wait command failure output; expected CLI diagnostic with captured stderr"
                );
            }
            assert_stopped(&source, label);
        }
    }

    #[test]
    fn observed_failure_is_preserved_when_exit_termination_also_fails() {
        let mut source = ScriptedEventSource::new([Event::ContainerExited { status: 17 }])
            .with_stop_failure(AdapterFailure::WaitTermination(io::Error::other(
                "could not reap podman wait",
            )));
        let mut sink = RecordingSink::default();

        let failure = run_wait(CONTAINER, &mut source, &mut |phrase| sink.record(phrase))
            .expect_err("container exit before readiness must fail");

        assert_eq!(
            failure.to_string(),
            format!(
                "cannot wait for moat server: container '{CONTAINER}' exited with status 17 before the server-start handshake"
            ),
            "input: container exit plus stop failure; expected observed exit failure preserved; actual: {failure}"
        );
        assert_stopped(&source, "container exit with stop failure");
    }
}
