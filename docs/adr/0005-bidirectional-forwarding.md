# Bidirectional command forwarding between moat client and moat server

The **moat client** and **moat server** communicate over a versioned, bidirectional, binary framed protocol on one Unix stream per **forwarded command**, with strict version equality and no compatibility layer for the old argv-only protocol. The protocol keeps argv, paths, environment entries, streams, signals, and exit outcomes as raw bytes; credit-based flow control in both directions and per-connection write serialization keep memory bounded and control frames reachable under backpressure. The server uses one blocking thread per connection instead of an async runtime and accepts connections concurrently. Each child runs directly without a shell in its requested working directory with the **moat devshell** environment overlaid by **forwarded environment** overrides and its own process group, under a child subreaper with termination escalation and reaping on exit, disconnect, timeout, or shutdown. Liveness probing is server-only, the client mirrors signals, job control, exit statuses, and Unix spawn classification, and server logs never contain environment values or child output. An incompatible **moat server** in an existing **moat container** fails explicitly and requires **manual teardown** rather than automatic container recreation.

## Considered Options

- **Keep the argv-only protocol or add a compatibility path.** Rejected because forwarding needs bidirectional streams, signals, and exit status, and compatibility would hide protocol mismatches.
- **Run commands serially in the project root, or add an async runtime.** Rejected because concurrent shells must not block each other, and blocking threads are sufficient without a new runtime.
- **Use JSON or Serde on the wire.** Rejected because raw byte preservation matters and the framing is simple enough to share directly in code.
- **Stream without flow-control credits, or probe from both sides.** Rejected because a slow consumer would grow buffers or block control frames, and only the server owns child lifecycle and cleanup.
- **Use per-command PID namespaces or cgroups.** Rejected because the container already provides rootless isolation; process groups and a subreaper cover ordinary descendants, while a deliberate `setsid` or double-fork daemon may escape until server shutdown.
- **Recreate containers on protocol changes, or report every failure as exit 1.** Rejected because freshness is bounded by ADR 0001 and shell conventions rely on signal, pipe, and `126`/`127` exit-status mirroring.

## Consequences

- Concurrent shells run forwarded commands with isolated output and no cross-connection ordering; server logs record only operational lines.
- Memory stays bounded and slow producers apply backpressure while probes and signals remain reachable.
- Ordinary descendants are cleaned up, reaped, and waited for; deliberately escaped daemons can survive until server shutdown.
- Exit codes, terminating signals, broken pipes, job control, and spawn classification behave like normal Unix commands across the boundary.
- Old servers require **manual teardown**, which preserves the cache, while the new server rejects old clients without executing malformed commands.
