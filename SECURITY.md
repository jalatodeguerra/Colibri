# Security policy

## Reporting a vulnerability

Please report a vulnerability privately, with GitHub's private vulnerability reporting: open the
repository's **Security** tab and choose **Report a vulnerability**. Please do not open a public
issue or pull request for it. If that button is not there, open an issue that asks for a private
way to report, and leave every detail of the problem out of it.

Include the script or Rust program that shows the problem, the commit you built it from, and what
you expected to happen.

## Supported versions

There is no release yet. Until 0.1, only the `main` branch is supported: a report is checked
against `main`, and a fix goes there.

## What is in scope

Colibri can run scripts you do not trust when it is embedded in a Rust program with no
capabilities and with the limits described in
[Running untrusted scripts](guide/embedding.md#running-untrusted-scripts). These are
vulnerabilities:

- A script that reaches the file system, the network, the environment, processes or C code
  without the capability that the guide says each one needs (a sandbox escape).
- A memory-safety bug in the runtime or in the native tier, that is, undefined behaviour reachable
  from a script.
- A script that gets past the instruction budget, the memory limit or a cancel where the guide
  says they hold, for example one that holds far more memory than the guide allows.
- A script that crashes the host process (an abort, a stack overflow of the host thread, an
  internal error that is not a Colibri panic or a documented `Error`) while the host's limits are
  set as the guide describes.

## What is out of scope

- Anything that a capability the host granted allows. `Cap::Os` can start programs, `Cap::Ffi` can
  call any C function, and a host binding runs as the host: none of them can be scoped, and the
  guide says so.
- Denial of service that the documented limits do not claim to stop, such as wall-clock time
  without a deadline in the host, CPU on thread tasks, memory up to about twice the memory limit,
  and blocking on a channel.
- The `colibri` command line tool running a script: it grants every capability, and it is meant
  for scripts you trust. A future release will let you narrow this.
- The HTTP client's loopback switch (`Client.set_allow_loopback`) is not protection against
  server-side request forgery, and a request to a private or link-local address is not a bug.
