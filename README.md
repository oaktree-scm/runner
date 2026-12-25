<img src="https://raw.githubusercontent.com/oaktree-scm/.github/main/headers/runner.svg">

# runner

The `oak-runner` program: takes pipeline jobs and runs each one isolated. [Oak](https://github.com/oaktree-scm) is a source control server: source code, reviews, issues, pipelines and releases in one program.

| Crate | What is in it |
|---|---|
| `oaktree-runner` | Takes jobs, isolates them, sends back what they said and made |
| `oaktree-guest` | The small program that runs a job inside the sandbox or the virtual machine |

Trusted jobs run in a sandbox. Code from strangers gets its own virtual machine. A job reaches the network only through a proxy that allows the hosts it named, and never sees the secrets sent to them.

[The operator guide](https://github.com/oaktree-scm/server/blob/main/crates/oaktree-server/guide/runners.md) says how to set one up.

## Work on it

```sh
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run --workspace
```

The tests use [cargo-nextest](https://nexte.st). They need `/dev/kvm`, Firecracker, bubblewrap, FUSE, a systemd user session and a guest kernel at `target/guest/vmlinux`; the operator guide names the one to use. CI runs only those that need none of this. The source has no `unsafe` code and no comments; [guard](https://github.com/oaktree-scm/guard) makes the build refuse both.

Oak is version 0.1 and has not been used in production. No license has been chosen yet, so the usual copyright rules apply. Found a security problem? [Report it privately](https://github.com/oaktree-scm/.github/blob/main/SECURITY.md).
