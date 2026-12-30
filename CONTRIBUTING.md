# Contributing Guide

> **English** | [简体中文](CONTRIBUTING.zh-CN.md)

Thank you for contributing code, documentation, or bug reports to Xiaomi Interconnect. This document outlines the workflow and standards for participating in the project. If you are an end user, start with the project homepage in [`README.md`](README.md).

## Getting Started

1. Read the [Project Architecture](docs/architecture.md) to understand the dependency boundaries across the desktop app, background daemon, business services, and Interconnect SDK.
2. Set up your platform toolchain following the [Build and Packaging Guide](docs/build.md) and complete an initial local build.
3. Create a dedicated branch from `main`. Keep each branch focused on a single topic, with commit messages that clearly summarize the purpose of each commit.
4. Run the [pre-submission verification](docs/build.md#debugging-gates-and-manual-regression-verification) after making your changes, then open a Pull Request.

## Reporting Issues

For connection, file transfer, or screen mirroring problems, export a redacted `.json.gz` diagnostic bundle from **Settings → Diagnostics** in the client first, then open an issue on [GitHub Issues](https://github.com/YunZiA/xiaomi-interconnect/issues).

Please include:

- Observed behavior, reproduction steps, and expected result;
- Desktop OS version and public phone marketing model name + OS version;
- Whether both devices use the same Xiaomi Account, same LAN, and Bluetooth;
- The redacted diagnostic bundle or stable error classifications from relevant logs.

Remove any serial numbers, short IDs, DIDs, MAC addresses, IP addresses, internal SKUs, personal nicknames, and local file paths before uploading attachments.

## Submitting Pull Requests

When opening a Pull Request, fill out the [PR checklist template](.github/pull_request_template.md) with a summary of changes, verification environment, steps, and results. Attach redacted screenshots for UI changes, and link relevant technical docs or regression tests for protocol or compatibility changes.

Before submitting, complete at least:

- `bash scripts/verify.sh`, which runs architecture gates, dependency checks, desktop app tests, and SDK verification;
- Targeted tests or manual verification directly covering your changes;
- `git diff --check` to ensure there are no whitespace errors;
- A privacy/redaction pass over all modified source files, tests, docs, and screenshots.

## Code and Documentation Guidelines

1. **Chinese comments in source code & internal technical docs**: New or modified source code comments and internal technical documentation comments must be written in Chinese, focusing on module responsibilities, public contracts, invariants, and boundary conditions.
2. **Deterministic regression tests**: Repeatable, long-lived behaviors should be covered by deterministic regression tests; comments do not replace tests.
3. **Strict device & privacy redaction**: Never include real test device identifiers or proprietary parameters in source code, tests, comments, documentation, or screenshots — including real short IDs, DIDs, MACs, IPs, internal SKUs, personal nicknames, or local paths. Always use clearly fictional placeholders in examples and screenshots, and mention at most public marketing model names in compatibility notes.
4. **Respect module boundaries**: Check the target file's responsibility boundaries before adding features. Cross-protocol, cross-platform, or cross-service logic belongs in the appropriate module rather than being piled into large entry files.
5. **Traceable protocol notes**: Link external protocol or platform behaviors to traceable docs, versions, or regression records whenever possible. Clearly mark unverified assumptions as unverified.

## Verification and Hardware Test Records

Automated tests cover protocol invariants, mock hardware, and dual-engine loopback. For cross-device compatibility and historical hardware verification boundaries, see the [Interconnect SDK Migration & Acceptance Record (Chinese)](docs/modules/10_sdk_migration.md) and [Logging & Diagnostics (Chinese)](docs/modules/14_logging_and_diagnostics.md). When recording device or OS test results, include only public marketing model names and OS versions, along with steps, observed outcomes, and verification dates.

## Related Documentation

- [Project Architecture](docs/architecture.md)
- [Build and Packaging Guide](docs/build.md)
- [Core Module Technical Docs (Chinese)](docs/modules/README.md)
- [Cross-Platform Interconnect SDK](interconnect-sdk/README.md)
- [Xiaomi Continuity Wire Protocol Spec (Chinese)](docs/xiaomi_protocol.md)
- [Xiaomi Continuity Wire Invariants (Chinese)](docs/xiaomi_continuity_wire_invariants.md)
- [In-Process Service API Contract (Chinese)](docs/service_api.md)
- [GPUI Desktop UI Architecture & Modal Invariants (Chinese)](docs/ui_architecture_and_modal_invariants.md)
