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

All seven milestones are built. Rivet receives webhooks from its GitHub App, stores them durably, indexes the pull request's base and head, and publishes a **Change Passport** check run listing changed files and symbols, downstream code with evidence, tests to run, related open pull requests, and what it couldn't determine. It also reads CI results, ranks CI checks by history, explains failed checks, warns of collisions with open pull requests, times review and CI waits (`rivet flow`) and serves its findings to agents (`rivet mcp`). ROMA runs its own, for its own repositories only.

- How it works: [docs/design.md](docs/design.md)
- Running your own: [docs/self-hosting.md](docs/self-hosting.md)
- ROMA's own: the GitHub App ([docs/rivetga-setup.md](docs/rivetga-setup.md)) and its hosting ([docs/fly.md](docs/fly.md))
- Measured speed: [docs/performance.md](docs/performance.md)

## Run it on your own hosting

There is no shared Rivet to install. You register your own GitHub App and run
Rivet on your own machine or hosting account, in seven steps and from about $4
a month, paid to your host: [docs/self-hosting.md](docs/self-hosting.md).

## Use it today, without hosting

The Change Passport runs on any local clone in well under a second, so
an agent or person can run it before opening a pull request:

```sh
cargo install --git https://github.com/ROMAGroup/Rivet --locked rivet-cli   # about a minute, once
git fetch origin main
rivet passport --repo-dir . --base origin/main --markdown
```

It lists the changed symbols, the code that depends on them, the tests to
run and what it couldn't determine. Rust, Python, JavaScript and
TypeScript are understood; other files are listed as changed. `rivet
<command> --help` prints every command.

Where Rivet runs with a database (`rivet worker`), agents can also ask it
over MCP: `rivet mcp --db FILE` serves `get_change_context`,
`get_validation_plan`, `explain_finding` and `report_work_result` on
stdio ([docs/design.md](docs/design.md), "Agent-Aware Integration").
`rivet flow --db FILE --repo github:OWNER/NAME --markdown` shows where
merged pull requests waited: review, CI or merging.

## License

Rivet is source-available, not open source: the
[PolyForm Perimeter License 1.0.1](LICENSE). You may run, change and share it
for any purpose, your company's work included, except to provide others with a
product that competes with Rivet, even a free one. Pass the license and its
`Required Notice` line on with every copy. The license text is what counts; for
anything it doesn't allow, contact ROMAGroup.
