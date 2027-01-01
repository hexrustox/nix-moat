//! Wait for the server-start handshake while watching the moat container.

use std::ffi::OsStr;
use std::io;
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::failure::{Detail, Failure, quote};
use crate::startup_handshake::{
    self, HandshakeOutcome, ReceiveError, STARTUP_SOCKET_PATH, startup_socket_failure,
};

const CONTAINER_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Outcome of consuming one pending startup handshake connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingHandshake {
    /// The connection sent no handshake bytes.
    Ignored,
    /// The launcher reported a state message phrase.
    State {
        /// Single-line phrase reported by the launcher.
        phrase: String,
    },
    /// The server reported readiness.
    Ready,
}

/// Receives and classifies one pending startup handshake connection.
///
/// Uses the same diagnostics as [`wait_for_server_start`] for invalid
/// handshakes and handshake adapter failures.
///
/// # Errors
///
/// Returns a [`Failure`] when the handshake is invalid or receiving it fails.
pub fn receive_pending_handshake(stream: UnixStream) -> Result<PendingHandshake, Failure> {
    match classify_handshake(startup_handshake::receive(stream)) {
        HandshakeClassification::Ignored => Ok(PendingHandshake::Ignored),
        HandshakeClassification::State { phrase } => Ok(PendingHandshake::State { phrase }),
        HandshakeClassification::Ready => Ok(PendingHandshake::Ready),
        HandshakeClassification::Invalid { reason } => {
            Err(handshake_failure("verify").cause(Detail::new(reason)))
        }
        HandshakeClassification::ConfigureTimeout(error) => {
            Err(startup_socket_failure("prepare").cause(error))
        }
        HandshakeClassification::Read(error) => Err(handshake_failure("read").cause(error)),
    }
}

enum HandshakeClassification {
    Ignored,
    State { phrase: String },
    Ready,
    Invalid { reason: String },
    ConfigureTimeout(io::Error),
    Read(io::Error),
}

fn classify_handshake(result: Result<HandshakeOutcome, ReceiveError>) -> HandshakeClassification {
    match result {
        Ok(HandshakeOutcome::Ignored) => HandshakeClassification::Ignored,
        Ok(HandshakeOutcome::State { phrase }) => HandshakeClassification::State { phrase },
        Ok(HandshakeOutcome::Ready) => HandshakeClassification::Ready,
        Ok(HandshakeOutcome::Invalid { reason }) => HandshakeClassification::Invalid { reason },
        Err(ReceiveError::ConfigureTimeout(error)) => {
            HandshakeClassification::ConfigureTimeout(error)
        }
        Err(ReceiveError::Read(error)) => HandshakeClassification::Read(error),
    }
}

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
    WaitCommand(Output),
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
/// The borrowed `listener` is mutated while waiting: it is set nonblocking,
/// used to accept handshake connections, and its active connection is shut
/// down when waiting stops.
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
        let container = container.to_owned();
        Self::start_with(
            listener,
            move || spawn_wait_child(&container),
            Arc::new(startup_handshake::receive),
        )
    }

    fn start_with(
        listener: &UnixListener,
        spawn_child: impl FnOnce() -> io::Result<Box<dyn WaitChild>>,
        receive: HandshakeReceiver,
    ) -> Self {
        let (sender, receiver) = mpsc::channel();
        let exit = ExitAdapter::start_with(&sender, spawn_child);
        let socket = SocketAdapter::start_with(listener, &sender, receive);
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
        let socket_result = self.socket.stop();
        let exit_result = self.exit.stop();
        socket_result.and(exit_result)
    }
}

/// Process operations the exit adapter needs from `podman wait`.
trait WaitChild: Send {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>>;
    fn wait_with_output(self: Box<Self>) -> io::Result<Output>;
    fn terminate(&mut self) -> io::Result<()>;
}

impl WaitChild for Child {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Child::try_wait(self)
    }

    fn wait_with_output(self: Box<Self>) -> io::Result<Output> {
        Child::wait_with_output(*self)
    }

    fn terminate(&mut self) -> io::Result<()> {
        let _ = Child::kill(self);
        Child::wait(self)?;
        Ok(())
    }
}

fn spawn_wait_child(container: &str) -> io::Result<Box<dyn WaitChild>> {
    let child = Command::new("podman")
        .args([OsStr::new("wait"), OsStr::new(container)])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    Ok(Box::new(child))
}

struct ExitState {
    stop: AtomicBool,
    termination_error: Mutex<Option<io::Error>>,
    child: Mutex<Option<Box<dyn WaitChild>>>,
}

struct ExitAdapter {
    state: Arc<ExitState>,
    worker: Option<JoinHandle<()>>,
}

impl ExitAdapter {
    fn start_with(
        events: &Sender<Event>,
        spawn_child: impl FnOnce() -> io::Result<Box<dyn WaitChild>>,
    ) -> Self {
        let child = match spawn_child() {
            Ok(child) => child,
            Err(error) => {
                let _ = events.send(Event::Failed(AdapterFailure::WaitSpawn(error)));
                return Self {
                    state: Arc::new(ExitState {
                        stop: AtomicBool::new(false),
                        termination_error: Mutex::new(None),
                        child: Mutex::new(None),
                    }),
                    worker: None,
                };
            }
        };
        let state = Arc::new(ExitState {
            stop: AtomicBool::new(false),
            termination_error: Mutex::new(None),
            child: Mutex::new(Some(child)),
        });
        let worker_state = Arc::clone(&state);
        let worker_events = events.clone();
        let worker = thread::Builder::new()
            .name("moat-start-wait-exit".to_owned())
            .spawn(move || run_exit_adapter(&worker_state, &worker_events));
        match worker {
            Ok(worker) => Self {
                state,
                worker: Some(worker),
            },
            Err(error) => {
                terminate_wait_child(&state.child, &state.termination_error);
                let _ = events.send(Event::Failed(AdapterFailure::WaitSpawn(io::Error::other(
                    format!("failed to start wait worker: {error}"),
                ))));
                Self {
                    state,
                    worker: None,
                }
            }
        }
    }

    fn stop(&mut self) -> Result<(), AdapterFailure> {
        self.state.stop.store(true, Ordering::Release);
        let worker_failure = self.worker.take().and_then(|worker| {
            worker
                .join()
                .err()
                .map(|_| AdapterFailure::WaitExit(io::Error::other("wait adapter worker panicked")))
        });
        terminate_wait_child(&self.state.child, &self.state.termination_error);
        let termination_failure = lock_mutex(&self.state.termination_error)
            .take()
            .map(AdapterFailure::WaitTermination);
        match worker_failure.or(termination_failure) {
            Some(failure) => Err(failure),
            None => Ok(()),
        }
    }
}

impl Drop for ExitAdapter {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn run_exit_adapter(state: &ExitState, events: &Sender<Event>) {
    loop {
        if state.stop.load(Ordering::Acquire) {
            terminate_wait_child(&state.child, &state.termination_error);
            return;
        }
        let try_wait = {
            let mut child = lock_mutex(&state.child);
            let Some(child) = child.as_mut() else {
                let _ = events.send(Event::Failed(AdapterFailure::WaitExit(io::Error::other(
                    format!(
                        "{} child disappeared while monitoring",
                        quote("podman wait")
                    ),
                ))));
                return;
            };
            child.try_wait()
        };
        match try_wait {
            Ok(None) => thread::sleep(CONTAINER_WAIT_POLL_INTERVAL),
            Ok(Some(_)) => {
                let child = lock_mutex(&state.child).take();
                let event = match child {
                    Some(child) => finish_wait(child),
                    None => Event::Failed(AdapterFailure::WaitExit(io::Error::other(format!(
                        "{} child disappeared before collecting its status",
                        quote("podman wait")
                    )))),
                };
                let _ = events.send(event);
                return;
            }
            Err(error) => {
                terminate_wait_child(&state.child, &state.termination_error);
                let _ = events.send(Event::Failed(AdapterFailure::WaitExit(error)));
                return;
            }
        }
    }
}

fn finish_wait(child: Box<dyn WaitChild>) -> Event {
    match child.wait_with_output() {
        Ok(output) => finish_wait_output(output),
        Err(error) => Event::Failed(AdapterFailure::WaitExit(error)),
    }
}

fn finish_wait_output(output: Output) -> Event {
    if !output.status.success() {
        return Event::Failed(AdapterFailure::WaitCommand(output));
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

fn terminate_wait_child(
    child: &Mutex<Option<Box<dyn WaitChild>>>,
    termination_error: &Mutex<Option<io::Error>>,
) {
    let mut child = lock_mutex(child);
    if let Some(mut child) = child.take() {
        record_termination(child.terminate(), termination_error);
    }
}

fn record_termination(result: io::Result<()>, termination_error: &Mutex<Option<io::Error>>) {
    if let Err(error) = result {
        *lock_mutex(termination_error) = Some(error);
    }
}

type HandshakeReceiver =
    Arc<dyn Fn(UnixStream) -> Result<HandshakeOutcome, ReceiveError> + Send + Sync>;

struct SocketState {
    stop: AtomicBool,
    active: Mutex<Option<UnixStream>>,
}

struct SocketAdapter {
    state: Arc<SocketState>,
    worker: Option<JoinHandle<()>>,
}

impl SocketAdapter {
    fn start_with(
        listener: &UnixListener,
        events: &Sender<Event>,
        receive: HandshakeReceiver,
    ) -> Self {
        let state = Arc::new(SocketState {
            stop: AtomicBool::new(false),
            active: Mutex::new(None),
        });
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
                    state,
                    worker: None,
                };
            }
        };
        let worker_state = Arc::clone(&state);
        let worker_events = events.clone();
        let worker = thread::Builder::new()
            .name("moat-start-wait-socket".to_owned())
            .spawn(move || {
                run_socket_adapter(&listener, &worker_state, &receive, &worker_events);
            });
        match worker {
            Ok(worker) => Self {
                state,
                worker: Some(worker),
            },
            Err(error) => {
                let _ = events.send(Event::Failed(AdapterFailure::SocketAccept(
                    io::Error::other(format!("failed to start socket worker: {error}")),
                )));
                Self {
                    state,
                    worker: None,
                }
            }
        }
    }

    fn stop(&mut self) -> Result<(), AdapterFailure> {
        self.state.stop.store(true, Ordering::Release);
        shutdown_active(&self.state.active);
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            return Err(AdapterFailure::SocketAccept(io::Error::other(
                "startup handshake socket worker panicked",
            )));
        }
        Ok(())
    }
}

impl Drop for SocketAdapter {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn run_socket_adapter(
    listener: &UnixListener,
    state: &SocketState,
    receive: &HandshakeReceiver,
    events: &Sender<Event>,
) {
    while !state.stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                if state.stop.load(Ordering::Acquire) {
                    return;
                }
                handle_connection(stream, state, receive, events);
                if state.stop.load(Ordering::Acquire) {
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
    state: &SocketState,
    receive: &HandshakeReceiver,
    events: &Sender<Event>,
) {
    let active_stream = match stream.try_clone() {
        Ok(active_stream) => active_stream,
        Err(error) => {
            let _ = events.send(Event::Failed(AdapterFailure::HandshakeRead(
                io::Error::other(format!(
                    "failed to duplicate startup handshake connection: {error}"
                )),
            )));
            return;
        }
    };
    *lock_mutex(&state.active) = Some(active_stream);
    if state.stop.load(Ordering::Acquire) {
        shutdown_active(&state.active);
        *lock_mutex(&state.active) = None;
        return;
    }
    let (done_sender, done_receiver) = mpsc::channel();
    let reader_events = events.clone();
    let reader_receive = Arc::clone(receive);
    let reader = thread::Builder::new()
        .name("moat-start-wait-handshake".to_owned())
        .spawn(move || {
            let event = handshake_event(reader_receive(stream));
            let _ = reader_events.send(event);
            let _ = done_sender.send(());
        });
    let reader = match reader {
        Ok(reader) => reader,
        Err(error) => {
            shutdown_active(&state.active);
            *lock_mutex(&state.active) = None;
            let _ = events.send(Event::Failed(AdapterFailure::HandshakeRead(
                io::Error::other(format!("failed to start startup handshake reader: {error}")),
            )));
            return;
        }
    };
    let reader_completed = loop {
        match done_receiver.recv_timeout(CONTAINER_WAIT_POLL_INTERVAL) {
            Ok(()) => break true,
            Err(RecvTimeoutError::Timeout) => {
                if state.stop.load(Ordering::Acquire) {
                    shutdown_active(&state.active);
                }
            }
            Err(RecvTimeoutError::Disconnected) => break false,
        }
    };
    let reader_panicked = reader.join().is_err();
    *lock_mutex(&state.active) = None;
    if reader_panicked {
        let _ = events.send(Event::Failed(AdapterFailure::HandshakeRead(
            io::Error::other("startup handshake reader panicked"),
        )));
    } else if !reader_completed {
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
    match classify_handshake(result) {
        HandshakeClassification::Ignored => Event::Ignored,
        HandshakeClassification::State { phrase } => Event::State { phrase },
        HandshakeClassification::Ready => Event::Ready,
        HandshakeClassification::Invalid { reason } => Event::Invalid { reason },
        HandshakeClassification::ConfigureTimeout(error) => {
            Event::Failed(AdapterFailure::HandshakeConfigureTimeout(error))
        }
        HandshakeClassification::Read(error) => Event::Failed(AdapterFailure::HandshakeRead(error)),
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
        AdapterFailure::WaitCommand(output) => wait_failure().command_failure("podman", &output),
        AdapterFailure::WaitInvalidStatus { status } => wait_failure().cause(Detail::new(format!(
            "{} reported invalid moat container exit status {}",
            quote("podman"),
            quote(status)
        ))),
    }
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
            "moat container {} exited with status {exit_status} before the server-start handshake",
            quote(container)
        )))
        .hint(format!(
            "inspect moat container logs with {}",
            quote(format!("podman logs {container}"))
        ))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::os::unix::process::ExitStatusExt;

    use super::*;
    use crate::test_support::TempDir;

    const CONTAINER: &str = "nix-moat-app-0123456789ab";

    const HANDSHAKE_PREPARE_TIMEOUT_DISPLAY: &str =
        "cannot prepare startup handshake socket '.nix-moat/startup.sock': timeout setup failed";
    const HANDSHAKE_READ_DISPLAY: &str =
        "cannot read server-start handshake from socket '.nix-moat/startup.sock': read failed";
    const INVALID_HANDSHAKE_DISPLAY: &str = "cannot verify server-start handshake from socket '.nix-moat/startup.sock': unknown frame kind 0x03";
    const WAIT_INVALID_STATUS_DISPLAY: &str = "cannot wait for moat server: 'podman' reported invalid moat container exit status 'not-a-status'";
    const WAIT_COMMAND_DISPLAY: &str =
        "cannot wait for moat server: 'podman' exited with status 125";
    const WAIT_COMMAND_CLI: &str = "moat-ctl: cannot wait for moat server: 'podman' exited with status 125\nError: wait failed\n";

    fn container_exit_display(status: i32) -> String {
        format!(
            "cannot wait for moat server: moat container '{CONTAINER}' exited with status {status} before the server-start handshake"
        )
    }

    fn container_exit_cli(status: i32) -> String {
        format!(
            "moat-ctl: cannot wait for moat server: moat container '{CONTAINER}' exited with status {status} before the server-start handshake\nmoat-ctl: hint: inspect moat container logs with 'podman logs {CONTAINER}'"
        )
    }

    fn wait_output(status: i32, stdout: &[u8], stderr: &[u8]) -> Output {
        Output {
            status: ExitStatus::from_raw(status),
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
        }
    }

    struct ScriptedEventSource {
        events: VecDeque<Event>,
        stop_failure: Option<AdapterFailure>,
        stop_calls: usize,
    }

    impl ScriptedEventSource {
        fn new(events: impl IntoIterator<Item = Event>) -> Self {
            Self {
                events: events.into_iter().collect(),
                stop_failure: None,
                stop_calls: 0,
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

    fn wait_with_scripted_source(
        source: &mut ScriptedEventSource,
    ) -> (Result<(), Failure>, RecordingSink) {
        let mut sink = RecordingSink::default();
        let result = run_wait(CONTAINER, source, &mut |phrase| sink.record(phrase));
        (result, sink)
    }

    fn assert_stop_called_once(source: &ScriptedEventSource, context: &str) {
        assert_eq!(
            source.stop_calls, 1,
            "{context}: expected wait loop to stop the event source exactly once; actual stop calls: {}",
            source.stop_calls
        );
    }

    fn assert_scripted_failure(
        source: &mut ScriptedEventSource,
        label: &str,
        expected_display: &str,
        expected_cli: Option<&str>,
    ) -> Failure {
        let (result, _sink) = wait_with_scripted_source(source);
        let failure = result.expect_err(label);
        assert_eq!(
            failure.to_string(),
            expected_display,
            "input: {label}; expected display: {expected_display:?}; actual: {failure}"
        );
        if let Some(expected_cli) = expected_cli {
            let actual_cli = failure.render_cli("moat-ctl");
            assert_eq!(
                actual_cli.as_slice(),
                expected_cli.as_bytes(),
                "input: {label}; expected CLI diagnostic: {expected_cli:?}; actual: {:?}",
                String::from_utf8_lossy(&actual_cli)
            );
        }
        assert_stop_called_once(source, label);
        failure
    }

    #[derive(Default)]
    struct FakeChildState {
        terminate_calls: usize,
        terminated: bool,
        reaped: bool,
    }

    struct FakeWaitChild {
        state: Arc<Mutex<FakeChildState>>,
        exit_status: Option<i32>,
        release_exit: Option<Receiver<()>>,
        panic_on_try_wait: Option<Sender<()>>,
        output: Option<Output>,
        terminate_error: Option<io::Error>,
    }

    impl FakeWaitChild {
        fn running(state: &Arc<Mutex<FakeChildState>>) -> Self {
            Self {
                state: Arc::clone(state),
                exit_status: None,
                release_exit: None,
                panic_on_try_wait: None,
                output: None,
                terminate_error: None,
            }
        }
    }

    impl WaitChild for FakeWaitChild {
        #[expect(
            clippy::panic_in_result_fn,
            reason = "test child injects a wait worker panic"
        )]
        fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            if let Some(entered) = self.panic_on_try_wait.take() {
                let _ = entered.send(());
                panic!("injected wait child try_wait panic");
            }
            if let Some(release) = self.release_exit.take() {
                let _ = release.recv();
            }
            Ok(self.exit_status.map(ExitStatus::from_raw))
        }

        fn wait_with_output(mut self: Box<Self>) -> io::Result<Output> {
            lock_mutex(&self.state).reaped = true;
            self.output
                .take()
                .ok_or_else(|| io::Error::other("fake wait child has no output"))
        }

        fn terminate(&mut self) -> io::Result<()> {
            let mut state = lock_mutex(&self.state);
            state.terminate_calls += 1;
            state.terminated = true;
            if let Some(error) = self.terminate_error.take() {
                return Err(error);
            }
            state.reaped = true;
            Ok(())
        }
    }

    fn bind_listener(temp: &TempDir) -> (std::path::PathBuf, UnixListener) {
        let path = temp.path.join("startup.sock");
        let listener = UnixListener::bind(&path).expect("test listener should bind");
        (path, listener)
    }

    fn ready_receiver(_stream: UnixStream) -> HandshakeOutcome {
        HandshakeOutcome::Ready
    }

    #[test]
    fn ready_before_container_exit_succeeds() {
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
        assert_stop_called_once(&source, "ready before container exit");
    }

    #[test]
    fn readiness_stops_production_exit_adapter_and_reaps_child() {
        let temp = TempDir::new();
        let (path, listener) = bind_listener(&temp);
        let client =
            UnixStream::connect(&path).expect("test handshake client should connect to listener");
        let child_state = Arc::new(Mutex::new(FakeChildState::default()));
        let child = FakeWaitChild::running(&child_state);
        let spawn_child = move || -> io::Result<Box<dyn WaitChild>> { Ok(Box::new(child)) };
        let receive: HandshakeReceiver = Arc::new(|stream| Ok(ready_receiver(stream)));
        let mut source = ProductionEventSource::start_with(&listener, spawn_child, receive);
        let mut sink = RecordingSink::default();

        let result = run_wait(CONTAINER, &mut source, &mut |phrase| sink.record(phrase));

        assert!(
            result.is_ok(),
            "input: readiness before container exit; expected: success; actual: {result:?}"
        );
        drop(source);
        drop(client);
        let state = lock_mutex(&child_state);
        assert!(
            state.terminated,
            "readiness must terminate the production exit adapter child"
        );
        assert!(
            state.reaped,
            "readiness must reap the production exit adapter child"
        );
        assert_eq!(
            state.terminate_calls, 1,
            "explicit stop followed by drop must terminate the exit child exactly once"
        );
    }

    #[test]
    fn container_exit_before_readiness_fails_with_status_and_log_hint() {
        let mut source = ScriptedEventSource::new([Event::ContainerExited { status: 17 }]);

        let failure = assert_scripted_failure(
            &mut source,
            "container exit status 17 before readiness",
            &container_exit_display(17),
            Some(&container_exit_cli(17)),
        );
        assert_eq!(
            failure.to_string(),
            container_exit_display(17),
            "input: container exit status 17 before readiness; expected summary and cause; actual: {failure}"
        );
    }

    #[test]
    fn ignored_probes_continue_until_readiness() {
        let mut source = ScriptedEventSource::new([Event::Ignored, Event::Ignored, Event::Ready]);

        let (result, sink) = wait_with_scripted_source(&mut source);

        assert!(
            result.is_ok(),
            "input: ignored probes then readiness; expected: success; actual: {result:?}"
        );
        assert!(
            sink.phrases.is_empty(),
            "input: ignored probes then readiness; expected: no relayed phrases; actual: {:?}",
            sink.phrases
        );
        assert_stop_called_once(&source, "ignored probes");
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

        let (result, sink) = wait_with_scripted_source(&mut source);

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
        assert_stop_called_once(&source, "relayed state messages");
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
            INVALID_HANDSHAKE_DISPLAY,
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
        assert_stop_called_once(&source, "invalid handshake");
    }

    #[test]
    fn adapter_failures_map_to_expected_diagnostics() {
        let cases: Vec<(&str, AdapterFailure, &str, Option<&str>)> = vec![
            (
                "handshake configure timeout",
                AdapterFailure::HandshakeConfigureTimeout(io::Error::other("timeout setup failed")),
                HANDSHAKE_PREPARE_TIMEOUT_DISPLAY,
                None,
            ),
            (
                "handshake read",
                AdapterFailure::HandshakeRead(io::Error::other("read failed")),
                HANDSHAKE_READ_DISPLAY,
                None,
            ),
            (
                "socket configure",
                AdapterFailure::SocketConfigure(io::Error::other("configure failed")),
                "cannot configure startup handshake socket '.nix-moat/startup.sock': configure failed",
                None,
            ),
            (
                "socket accept",
                AdapterFailure::SocketAccept(io::Error::other("accept failed")),
                "cannot accept startup handshake socket '.nix-moat/startup.sock': accept failed",
                None,
            ),
            (
                "wait spawn",
                AdapterFailure::WaitSpawn(io::Error::other("spawn failed")),
                "cannot wait for moat server: spawn failed",
                None,
            ),
            (
                "wait exit",
                AdapterFailure::WaitExit(io::Error::other("exit failed")),
                "cannot wait for moat server: exit failed",
                None,
            ),
            (
                "wait termination",
                AdapterFailure::WaitTermination(io::Error::other("termination failed")),
                "cannot wait for moat server: termination failed",
                None,
            ),
            (
                "wait command",
                AdapterFailure::WaitCommand(wait_output(125 << 8, b"", b"Error: wait failed\n")),
                WAIT_COMMAND_DISPLAY,
                Some(WAIT_COMMAND_CLI),
            ),
            (
                "wait invalid status",
                AdapterFailure::WaitInvalidStatus {
                    status: "not-a-status".to_owned(),
                },
                WAIT_INVALID_STATUS_DISPLAY,
                None,
            ),
        ];

        for (label, failure_event, expected_display, expected_cli) in cases {
            let mut source = ScriptedEventSource::new([Event::Failed(failure_event)]);
            assert_scripted_failure(&mut source, label, expected_display, expected_cli);
        }
    }

    #[test]
    fn exit_termination_failure_on_readiness_fails_with_wait_diagnostic() {
        let mut source = ScriptedEventSource::new([Event::Ready]).with_stop_failure(
            AdapterFailure::WaitTermination(io::Error::other("could not reap 'podman wait'")),
        );

        let failure = assert_scripted_failure(
            &mut source,
            "termination failure after readiness",
            "cannot wait for moat server: could not reap 'podman wait'",
            None,
        );
        assert_eq!(
            failure.to_string(),
            "cannot wait for moat server: could not reap 'podman wait'",
            "input: termination failure after readiness; expected wait diagnostic; actual: {failure}"
        );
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
            container_exit_display(17),
            "input: container exit event before pending handshake failure; expected exit diagnostic; actual: {failure}"
        );
        assert_eq!(
            source.remaining_events(),
            1,
            "input: exit before pending handshake failure; expected later handshake failure left unconsumed; actual remaining: {}",
            source.remaining_events()
        );
        assert_stop_called_once(&source, "container exit with pending handshake failure");
    }

    #[test]
    fn container_exit_wins_over_partial_handshake_reader_and_joins_it() {
        let temp = TempDir::new();
        let (path, listener) = bind_listener(&temp);
        let mut client =
            UnixStream::connect(&path).expect("test handshake client should connect to listener");
        client
            .write_all(&[0x01, 0x05, 0x00])
            .expect("partial handshake frame should be writable");
        client
            .flush()
            .expect("partial handshake frame should flush");

        let child_state = Arc::new(Mutex::new(FakeChildState::default()));
        let (release_exit_tx, release_exit_rx) = mpsc::channel();
        let mut child = FakeWaitChild::running(&child_state);
        child.exit_status = Some(0);
        child.release_exit = Some(release_exit_rx);
        child.output = Some(wait_output(0, b"17\n", b""));
        let spawn_child = move || -> io::Result<Box<dyn WaitChild>> { Ok(Box::new(child)) };

        let (reader_started_tx, reader_started_rx) = mpsc::channel();
        let reader_finished = Arc::new(AtomicBool::new(false));
        let finished = Arc::clone(&reader_finished);
        let receive: HandshakeReceiver = Arc::new(
            move |stream: UnixStream| -> Result<HandshakeOutcome, ReceiveError> {
                let mut stream = stream;
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(None);
                let mut header = [0_u8; 3];
                let mut filled = 0;
                while filled < header.len() {
                    match stream.read(&mut header[filled..]) {
                        Ok(0) => break,
                        Ok(bytes) => filled += bytes,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                let _ = reader_started_tx.send(filled);
                let mut next = [0_u8; 1];
                let _ = stream.read(&mut next);
                finished.store(true, Ordering::Release);
                Ok(HandshakeOutcome::Ignored)
            },
        );
        let mut source = ProductionEventSource::start_with(&listener, spawn_child, receive);

        assert_eq!(
            reader_started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("partial handshake reader should start"),
            3,
            "partial handshake reader should consume all partial frame bytes before blocking"
        );
        release_exit_tx
            .send(())
            .expect("container exit release should send");
        let mut sink = RecordingSink::default();
        let failure = run_wait(CONTAINER, &mut source, &mut |phrase| sink.record(phrase))
            .expect_err("container exit must win over a pending partial handshake");

        assert_eq!(
            failure.to_string(),
            container_exit_display(17),
            "input: container exit during partial handshake frame; expected exit diagnostic; actual: {failure}"
        );
        assert!(
            reader_finished.load(Ordering::Acquire),
            "container exit must shut down and join the pending handshake reader without detaching it"
        );
        let state = lock_mutex(&child_state);
        assert!(
            state.reaped,
            "container exit collection must reap the exited wait child"
        );
        drop(source);
        drop(client);
    }

    #[test]
    fn socket_adapter_stop_shuts_down_and_joins_pending_reader() {
        let temp = TempDir::new();
        let (path, listener) = bind_listener(&temp);
        let client =
            UnixStream::connect(&path).expect("test handshake client should connect to listener");
        let (started_tx, started_rx) = mpsc::channel();
        let reader_finished = Arc::new(AtomicBool::new(false));
        let finished = Arc::clone(&reader_finished);
        let receive: HandshakeReceiver = Arc::new(
            move |stream: UnixStream| -> Result<HandshakeOutcome, ReceiveError> {
                let mut stream = stream;
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(None);
                let _ = started_tx.send(());
                let mut byte = [0_u8; 1];
                let _ = stream.read(&mut byte);
                finished.store(true, Ordering::Release);
                Ok(HandshakeOutcome::Ignored)
            },
        );
        let (events_tx, events_rx) = mpsc::channel();
        let mut adapter = SocketAdapter::start_with(&listener, &events_tx, receive);
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("pending handshake reader should start");

        let result = adapter.stop();

        assert!(
            result.is_ok(),
            "socket adapter stop should join the pending reader cleanly; actual: {result:?}"
        );
        assert!(
            reader_finished.load(Ordering::Acquire),
            "socket adapter stop must shut down the active connection and join its reader"
        );
        match events_rx.try_recv() {
            Ok(Event::Ignored) => {}
            other => {
                panic!("expected pending reader to report an ignored probe; actual: {other:?}")
            }
        }
        drop(adapter);
        drop(client);
    }

    #[test]
    fn reader_panic_reports_handshake_read_failure() {
        let temp = TempDir::new();
        let (path, listener) = bind_listener(&temp);
        let client =
            UnixStream::connect(&path).expect("test handshake client should connect to listener");
        let receive: HandshakeReceiver = Arc::new(
            |_stream: UnixStream| -> Result<HandshakeOutcome, ReceiveError> {
                panic!("injected handshake reader panic");
            },
        );
        let (events_tx, events_rx) = mpsc::channel();
        let mut adapter = SocketAdapter::start_with(&listener, &events_tx, receive);
        let event = events_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reader panic should report an adapter failure event");

        match event {
            Event::Failed(AdapterFailure::HandshakeRead(error)) => {
                assert_eq!(
                    error.to_string(),
                    "startup handshake reader panicked",
                    "reader panic should surface through the handshake read failure"
                );
            }
            other => panic!("expected handshake read failure; actual: {other:?}"),
        }
        assert!(
            adapter.stop().is_ok(),
            "socket worker should join cleanly after reporting a reader panic"
        );
        drop(client);
    }

    #[test]
    fn exit_worker_panic_reports_wait_failure_and_terminates_child() {
        let child_state = Arc::new(Mutex::new(FakeChildState::default()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let mut child = FakeWaitChild::running(&child_state);
        child.panic_on_try_wait = Some(entered_tx);
        let spawn_child = move || -> io::Result<Box<dyn WaitChild>> { Ok(Box::new(child)) };
        let (events_tx, _events_rx) = mpsc::channel();
        let mut adapter = ExitAdapter::start_with(&events_tx, spawn_child);
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("exit worker should poll the wait child");

        let failure = adapter
            .stop()
            .expect_err("exit worker panic must be reported as a stop failure");

        assert_eq!(
            adapter_failure(failure).to_string(),
            "cannot wait for moat server: wait adapter worker panicked",
            "exit worker panic must map to a wait failure"
        );
        let state = lock_mutex(&child_state);
        assert!(
            state.terminated && state.reaped,
            "stop after exit worker panic must still terminate and reap the wait child"
        );
    }

    #[test]
    fn socket_worker_panic_reports_socket_failure() {
        let state = Arc::new(SocketState {
            stop: AtomicBool::new(false),
            active: Mutex::new(None),
        });
        let probe_state = Arc::clone(&state);
        let mut adapter = SocketAdapter {
            state,
            worker: Some(thread::spawn(|| panic!("injected socket worker panic"))),
        };

        let failure = adapter
            .stop()
            .expect_err("socket worker panic must be reported as a stop failure");

        assert_eq!(
            adapter_failure(failure).to_string(),
            "cannot accept startup handshake socket '.nix-moat/startup.sock': startup handshake socket worker panicked",
            "socket worker panic must map to a socket failure"
        );
        assert!(
            probe_state.stop.load(Ordering::Acquire),
            "stop must signal the socket worker before joining it"
        );
    }

    #[test]
    fn production_stop_stops_both_adapters_when_socket_stop_fails() {
        let child_state = Arc::new(Mutex::new(FakeChildState::default()));
        let child: Box<dyn WaitChild> = Box::new(FakeWaitChild::running(&child_state));
        let exit_state = Arc::new(ExitState {
            stop: AtomicBool::new(false),
            termination_error: Mutex::new(None),
            child: Mutex::new(Some(child)),
        });
        let exit_probe = Arc::clone(&exit_state);
        let exit = ExitAdapter {
            state: exit_state,
            worker: None,
        };
        let socket_state = Arc::new(SocketState {
            stop: AtomicBool::new(false),
            active: Mutex::new(None),
        });
        let socket_probe = Arc::clone(&socket_state);
        let socket = SocketAdapter {
            state: socket_state,
            worker: Some(thread::spawn(|| panic!("injected socket worker panic"))),
        };
        let (_events_tx, receiver) = mpsc::channel();
        let mut source = ProductionEventSource {
            receiver,
            socket,
            exit,
        };

        let failure = source
            .stop()
            .expect_err("socket worker panic must fail production stop");

        assert_eq!(
            adapter_failure(failure).to_string(),
            "cannot accept startup handshake socket '.nix-moat/startup.sock': startup handshake socket worker panicked",
            "production stop must report the socket worker panic"
        );
        assert!(
            socket_probe.stop.load(Ordering::Acquire),
            "production stop must signal the socket adapter"
        );
        assert!(
            exit_probe.stop.load(Ordering::Acquire),
            "production stop must still signal the exit adapter after a socket stop failure"
        );
        let state = lock_mutex(&child_state);
        assert!(
            state.terminated && state.reaped,
            "production stop must still terminate and reap the exit child"
        );
    }

    #[test]
    fn relay_sink_panic_drops_and_cleans_up_production_adapters() {
        let temp = TempDir::new();
        let (path, listener) = bind_listener(&temp);
        let client =
            UnixStream::connect(&path).expect("test handshake client should connect to listener");
        let child_state = Arc::new(Mutex::new(FakeChildState::default()));
        let child = FakeWaitChild::running(&child_state);
        let spawn_child = move || -> io::Result<Box<dyn WaitChild>> { Ok(Box::new(child)) };
        let receive: HandshakeReceiver = Arc::new(
            |_stream: UnixStream| -> Result<HandshakeOutcome, ReceiveError> {
                Ok(HandshakeOutcome::State {
                    phrase: "starting moat server".to_owned(),
                })
            },
        );

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut source = ProductionEventSource::start_with(&listener, spawn_child, receive);
            let _ = run_wait(CONTAINER, &mut source, &mut |_| {
                panic!("injected relay sink panic");
            });
        }));

        assert!(
            panicked.is_err(),
            "relay sink panic should propagate out of the wait"
        );
        let state = lock_mutex(&child_state);
        assert!(
            state.terminated && state.reaped,
            "unwinding out of the wait must terminate and reap the exit child"
        );
        assert_eq!(
            state.terminate_calls, 1,
            "unwind cleanup must terminate the exit child exactly once"
        );
        drop(client);
    }

    #[test]
    fn handshake_receive_failures_and_invalid_outcomes_map_to_expected_diagnostics() {
        let cases: Vec<(&str, Result<HandshakeOutcome, ReceiveError>, &str)> = vec![
            (
                "handshake configure timeout",
                Err(ReceiveError::ConfigureTimeout(io::Error::other(
                    "timeout setup failed",
                ))),
                HANDSHAKE_PREPARE_TIMEOUT_DISPLAY,
            ),
            (
                "handshake read",
                Err(ReceiveError::Read(io::Error::other("read failed"))),
                HANDSHAKE_READ_DISPLAY,
            ),
            (
                "invalid handshake outcome",
                Ok(HandshakeOutcome::Invalid {
                    reason: "unknown frame kind 0x03".to_owned(),
                }),
                INVALID_HANDSHAKE_DISPLAY,
            ),
        ];

        for (label, receive_result, expected_display) in cases {
            let event = handshake_event(receive_result);
            let mut source = ScriptedEventSource::new([event]);
            assert_scripted_failure(&mut source, label, expected_display, None);
        }
    }

    #[test]
    fn podman_wait_output_parses_exit_status_and_maps_failures() {
        let cases: Vec<(&str, Event, String, Option<&str>)> = vec![
            (
                "numeric container exit status",
                finish_wait_output(wait_output(0, b"17\n", b"")),
                container_exit_display(17),
                None,
            ),
            (
                "invalid container exit status",
                finish_wait_output(wait_output(0, b" not-a-status \n", b"")),
                WAIT_INVALID_STATUS_DISPLAY.to_owned(),
                None,
            ),
            (
                "podman wait command failure",
                finish_wait_output(wait_output(125 << 8, b"", b"Error: wait failed\n")),
                WAIT_COMMAND_DISPLAY.to_owned(),
                Some(WAIT_COMMAND_CLI),
            ),
        ];

        for (label, event, expected_display, expected_cli) in cases {
            let mut source = ScriptedEventSource::new([event]);
            assert_scripted_failure(&mut source, label, expected_display.as_str(), expected_cli);
        }
    }

    #[test]
    fn observed_failure_is_preserved_when_exit_termination_also_fails() {
        let mut source = ScriptedEventSource::new([Event::ContainerExited { status: 17 }])
            .with_stop_failure(AdapterFailure::WaitTermination(io::Error::other(
                "could not reap 'podman wait'",
            )));

        assert_scripted_failure(
            &mut source,
            "container exit with stop failure",
            &container_exit_display(17),
            None,
        );
    }
}
