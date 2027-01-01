# Contributing to Prism

[中文用户指南](docs/guide/zh/start.md) · [English user guide](docs/guide/en/start.md) · [Security reports](SECURITY.md)

## Find the right document

| Task | Read |
| --- | --- |
| Understand the components | [Architecture](docs/development/architecture.md) and [security boundaries](docs/development/security.md) |
| Set up a build | [Linux and Android](docs/guide/en/build.md), [packaging and platforms](docs/development/building.md) |
| Change an MCP tool or a CLI | [MCP](docs/reference/mcp.md), [Gateway](docs/reference/gateway.md), [identity commands](docs/reference/identity.md), [approvals](docs/reference/approvals.md) |
| Change state or concurrency | [Identity](docs/decisions/identity.md), [message delivery](docs/decisions/message-delivery.md), [app policies](docs/decisions/app-policies.md) |
| Test without a personal device | [Test commands](docs/development/testing.md) and [Android emulator](docs/development/emulator.md) |
| Edit a guide or the website | [Site maintenance](docs/development/website.md) |
| Prepare a release | [Release procedure](docs/development/releasing.md) and [installation notes](packaging/release/INSTALL.en.md) |
| Check known limitations | [Handoff](HANDOFF.md) |

The user guides are bilingual. Some engineering references are in Chinese. Component ownership and non-negotiable implementation rules live in [AGENTS.md](AGENTS.md).

## Before opening a pull request

1. Reproduce issues with synthetic data and disposable identities. Keep real devices and model accounts out of the default test path.
2. Keep the headless workspace independent of the optional viewer. Check both lockfiles when changing shared dependencies.
3. Run the checks for the affected components and both Rust suites. Verify APK permissions and the headless proxy's platform dependencies. Keep compiler warnings at zero.
4. Update user-facing instructions in both languages. Keep test counts and migration notes in the handoff.
5. Sign commits with GPG. In the pull request, describe the user-visible change, scope of testing and any remaining limitations.

Never include private keys, pairing links, real notifications, personal paths, screenshots of private data or locally signed binaries in a change. Preserve existing APK signing files when cleaning the tree.
