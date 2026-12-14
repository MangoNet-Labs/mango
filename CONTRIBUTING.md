# Contributing to Mango  

Thank you for your interest in contributing to Mango. We welcome all contributions that help improve the project. This guide outlines how you can get involved and key coding conventions to follow.

## Getting Started  

1. **Fork & Clone** – Fork the repository and clone it locally.  
2. **Set Up** – Install dependencies and configure your environment using the [Developer Guide](https://docs.mangonet.io/docs/developers/quick-guide).  
3. **Choose an Issue** – Check the issue tracker for open tasks or propose your own.  
4. **Work on Changes** – Create a new branch for your contribution.  
5. **Commit & Push** – Follow best practices for commit messages and push your branch.  
6. **Submit a Pull Request (PR)** – Open a PR with a clear description of your changes.  

## Code Quality & Conventions  

### Rust  
- Use `rustfmt` for formatting and `cargo clippy` for linting.  
- Handle errors gracefully using `Result` and `Option`.  
- Keep the code safe and efficient, adhering to Rust’s memory safety features.  

### Move  
- Use explicit types where necessary and keep code readable.  
- Ensure safety and clarity, especially in smart contract logic.  
- Write tests and provide documentation where applicable.

## Contribution Guidelines  

- **Follow Coding Standards** – Stick to the Rust and Move best practices outlined above.  
- **Keep PRs Focused** – One feature or fix per PR to make reviews easier.  
- **Respect Feedback** – Be open to code reviews and constructive criticism.  
- **Security & Privacy** – Avoid exposing sensitive data in commits or discussions.  

## Reporting Issues  

If you find a bug or have a feature request:  
- Check if it’s already reported in our [Discord](https://discord.com/invite/mangonetwork).  
- If not, open a new issue with a clear title and detailed description.  
- Provide steps to reproduce, expected behavior, and screenshots if applicable.  

## Community & Support  

Join the discussion on **[Discord](https://discord.com/invite/mangonetwork)** or reach out via **[Telegram](https://t.me/MangoOS_Network)** for any questions. 

By contributing, you agree to follow the **[Code of Conduct](CODE_OF_CONDUCT.md)**. We appreciate your support in making Mango better.

## Rust toolchain

The workspace pins Rust 1.100.1 and rustfmt in [rust-toolchain.toml](rust-toolchain.toml).
From the repository root, use rustup to install the toolchain and check the
default node build against the checked-in lockfile.

```sh
rustup toolchain install 1.100.1 --profile minimal --component rustfmt
rustc --version
cargo check --locked -p mgo-node
```

If all dependencies are cached, add `--offline` to the Cargo command.
To use the same build environment as the ARM64 RPC job, build the image with
`docker build --tag mango-ci-toolchain ci`. Keep the Rust version in
[ci/Dockerfile](ci/Dockerfile) and the workspace pin in sync.

## Repository checks

- Run `bash ci/check.sh quick` before requesting review. Pass a base commit to check whitespace across a committed branch.
- Run `bash ci/check.sh rpc-regressions` for cursor behavior, schema feature groups, and startup logging. Run `bash ci/check.sh rpc-config` for configuration defaults and the offline configuration CLI. Use the pinned CI environment and the checked-in `Cargo.lock`.
- See the [GraphQL configuration examples](crates/mgo-graphql-rpc/README.md#validating-configuration) for the two supported configuration formats.
- GitHub Actions runs the quick check on push and pull requests. The ARM64 RPC regression job can be dispatched manually. Set the repository variable `MANGO_RPC_NIGHTLY` to `true` to enable the scheduled run. The job uses one Cargo job and a Docker memory cap of 12 GiB.
- Report security findings privately using [SECURITY.md](SECURITY.md).
