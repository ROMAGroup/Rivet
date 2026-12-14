**Rivet - Engineering Intelligence & Control GitHub App**

Rivet helps development teams understand, validate, and optimize their software engineering workflows.

Connect pull requests, code changes, builds, tests, dependencies, and CI activity into one unified engineering intelligence platform.

**What Rivet does:**

- **Change Intelligence:** Understand the impact of code changes, affected components, dependencies, and potential risks.
- **Adaptive Validation:** Identify relevant tests and validation requirements based on actual code changes.
- **Failure Forensics:** Correlate build and test failures, investigate regressions, and identify likely root causes.
- **Collision Radar:** Detect potentially incompatible concurrent changes before they become integration problems.
- **Pull Request Intelligence:** Track review bottlenecks, dependencies, and the complete lifecycle of changes.
- **Build Intelligence:** Monitor build performance, test execution, and CI efficiency.
- **Engineering Analytics:** Identify systemic bottlenecks and opportunities to improve development workflows.

**Built for modern software development, including AI-assisted and agentic coding environments.**

Rivet works alongside your existing tools and CI infrastructure. It does not require replacing your development environment, test runners, or coding agents.

**Understand every change. Validate what matters. Keep engineering moving.**

## Status

Milestone 1 is built: Rivet receives RivetGA webhooks, stores them durably, indexes the pull request's base and head, and publishes a **Change Passport** check run listing changed files and symbols, downstream code with evidence, tests to run, related open pull requests, and what it couldn't determine. Validation, forensics, collision and flow modules are planned, not built. Rivet is not hosted yet; it is ready for Fly.io ([docs/fly.md](docs/fly.md)).

- How it works: [docs/design.md](docs/design.md)
- Connecting RivetGA and hosting options: [docs/rivetga-setup.md](docs/rivetga-setup.md)
- Hosting on Fly.io: [docs/fly.md](docs/fly.md)
- Measured speed: [docs/performance.md](docs/performance.md)

Try it on any local clone:

```sh
cargo build --release
target/release/rivet passport --repo-dir <clone> --base main --markdown
```
