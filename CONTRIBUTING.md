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

## Repository checks

- Use the exact Rust 1.100.1 toolchain in `rust-toolchain.toml` and the checked-in `Cargo.lock`. `ci/Dockerfile` pins the official `rust:1.100.1-bookworm` multi-platform image by its verified OCI index digest and installs the matching `rustfmt` component. The digest includes ARM64 and AMD64 manifests; changing it requires checking the official manifest and recording the compiler versions.
- Rust 1.75 build support is not retained by this toolchain/dependency upgrade. Compatibility with existing account algorithms, addresses, signatures and transaction bytes is checked separately from compiler compatibility.
- Run `bash ci/check.sh quick` before requesting review. Pass a base commit to check whitespace across a committed branch. This mode runs local shell/Git/file checks; it does not invoke Cargo, install a toolchain, generate or read wallet keys, submit transactions, or access the network.
- Run `bash ci/check.sh rpc-regressions` for cursor behavior, schema feature groups, and startup logging. Run `bash ci/check.sh rpc-config` for configuration defaults and the offline configuration CLI.
- Run `bash ci/check.sh pq-standard-vectors` for the checked-in ML-DSA-65 standard-vector and authenticator/transaction tests in `mgo-types`. Fixtures are public test material; tests do not download vectors or add PQClean to production dependencies.
- Run `bash ci/check.sh pq-regressions` for those checks plus feature-enabled classical compatibility, independent U256 arithmetic/conversion references, protocol gates, core verification/cache/fallback behavior and CLI unit tests. Run `bash ci/check.sh pq-default` separately for the feature-disabled parser/protocol gates, classical compatibility and the same U256 integration suite. Each selected test filter must execute at least one test; zero matching tests fails the check.
- The PQ modes use `cargo test --locked --jobs 1`. They can compile substantial parts of the workspace and fetch locked public dependencies on a fresh cache. They do not launch a network, deploy a registry or validate an existing-account migration. Feature-disabled and feature-enabled checks run as separate Cargo invocations to avoid feature unification masking the default-off behavior.
- GitHub Actions runs only the quick check automatically on push and pull requests. The ARM64 RPC job and PQ matrix can be dispatched manually. Set `MANGO_RPC_NIGHTLY` or `MANGO_PQ_NIGHTLY` to `true` to enable that scheduled job explicitly. The PQ matrix runs `pq-regressions` and `pq-default` with one Cargo job and a Docker memory cap of 12 GiB; `pq-default` checks targeted tests, not a full default node/CLI build.
- Before a release, separately build the default and PoC node/CLI targets, check normal/PoC CLI processes, and run the authorized isolated local-transfer acceptance. Record source/lock/image hashes, exact commands, toolchain versions, executed test counts, logs, exit/OOM status and any unrun checks. These CI entry points do not activate a network or approve production cryptography.
- When a new-toolchain check fails, reproduce it on unmodified official upstream under the same environment first. Record dependency/cache preparation failures separately. For an upstream compiler incompatibility, retain the original failure and compare a baseline containing only the necessary compatibility fix with the candidate. Do not change chain domains or historical protocol bytes to make stale fixtures pass.
- See the [GraphQL configuration examples](crates/mgo-graphql-rpc/README.md#validating-configuration) for the two supported configuration formats.
- Report security findings privately using [SECURITY.md](SECURITY.md).
