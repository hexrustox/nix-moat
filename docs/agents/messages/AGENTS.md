# Message Docs Gate

These rules govern what belongs in this directory. Apply them to every line.

A message doc admits only **message rules**: statements that pass all three tests:

- **Message-facing:** it changes what a message says, how it is shaped, when it is emitted or withheld, or where it goes.
- **General:** it applies to every message of that kind, not to one binary, subcommand, environment variable, or code path.
- **Writer-needed:** someone adding or changing a message consults it before writing the message, without reading the source.

Anything else is a **contract**. Contracts belong where they are enforced: tests, code, or an ADR. A message doc may point to a contract, but must not restate it.
