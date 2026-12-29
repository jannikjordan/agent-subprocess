# Delivery plan

What has shipped and what is planned.

## Delivery order

Each phase is one or more PRs into `dev` with independent review.

### Completed foundation and workflow features

The protocol, Rust core, release pipeline and Python cutover shipped in 0.4.0. Resume and interactive sessions followed in 0.5.0 and 0.5.1.

Later releases added workflow, authentication, usage, tool and model features. See the [changelog](../../CHANGELOG.md) for milestones and release evidence.

See [source installation](../guides/install-and-pin.md#install-from-source) for the core requirement and [release checks](../maintain/ci-and-dependencies.md) for packaging and smoke tests.

### Ongoing verification

Fix known bugs in the core and Python SDK. Record live workflow checks on macOS, Linux and Windows in the [support table](../reference/support-table.md#feature-support). Evidence applies only to tested routes.

### Planned SDKs and tools

1. **C# SDK (planned).** `Client.RunAsync`, `Client.StartAsync` returning a
    session with `IAsyncEnumerable<RunEvent>`, `CancellationToken` support,
    `ListProvidersAsync`, an interactive session type and the same inherited
    features. Added to the release pipeline and smoke tests. It comes before
    Node.js because the first interactive consumer is a C# application.
2. **Node.js SDK (planned).** `client.run`, `client.start` with an async
    iterator and `AbortSignal`, `client.listProviders` and an interactive
    session. It inherits the same features from the core. Added to the
    release pipeline and smoke tests.
3. **Tool integrations.** Build and document bounded provider-supported
    integrations. The consuming app selects and authorizes the tools and
    can surface tool status or validated results through the session.
