# wright

A from-source package manager for Linux.

Wright uses a ship-maintenance metaphor: `plan.toml` defines how to manufacture
one replacement **part**, the finished `.wright.tar.zst` is that installable
**part**, and the live machine is the ship that keeps sailing while parts are
replaced.

Wright is **plans-first**: the primary distribution model for packaged
installations and ordinary users is a signed **remote Git `plans` repository**
configured under `/etc/wright/repos.d/*.toml` (`wright sync` + local sandboxed
builds). Built `.wright.tar.zst` parts remain local inventory, rollback, and
audit artifacts by default, while optional prebuilt binary channels (`--binary`,
ADR-0084 / ADR-0088) are retained as an opt-in capability when a distribution
chooses to publish prebuilt parts in the future.
See [Distribution Model](docs/explanation/distribution-model.md) and
[Synchronize a plan repository](docs/how-to/sync-repositories.md).

## Features

- Declarative TOML plans
- Sandboxed builds via Linux namespaces and OverlayFS
- Transactional install / upgrade / remove
- Local part inventory for reuse and rollback
- Source-first maintenance through wave-aware `wright install`
- Declarative local and remote plan repositories via `[[repos]]` and pure-Rust `wright sync`
- Target-root provisioning with `wright launch`, including boot contracts and target-context finalize hooks
- RootFS image export with `wright image` (squashfs + manifest)

## Build

```sh
scripts/install.sh                 # build + install to /usr (same path as the wright package)
scripts/install.sh --with-config   # also seed /etc/wright/config.toml and drop-in dirs
scripts/install.sh --with-config --repo-dropin packaging/50-official.toml.example  # seed a remote repo drop-in
```

The script builds a release binary and installs it with the generated man
pages and bash/zsh/fish completions. It uses sudo or doas only when the
prefix is not writable. See `scripts/install.sh --help` for `--prefix`,
`--destdir` (packaging), `--no-build` and `--uninstall`.

## Quick Start

`wright install` drives the full source-first pipeline — fetch, build, seal,
deploy — in one command:

```bash
wright install hello
wright clean --stale
wright list
```

For separated unprivileged build and privileged deploy, run: `wright build --seal hello`,
then `sudo wright install --no-build hello` (or `sudo wright install ./path/to/hello.wright.tar.zst`).

## Documentation

Wright's documentation follows the [Diátaxis](https://diataxis.fr/) framework.

| Section | Description |
|---------|-------------|
| [Tutorials](docs/tutorials/) | Step-by-step guides to learn Wright |
| [How-to Guides](docs/how-to/) | Task-oriented recipes for specific problems |
| [Reference](docs/reference/) | Lookup tables for config, API, and CLI values |
| [Explanation](docs/explanation/) | Discussions of why things work as they do |
| [ADR](docs/adr/) | Architecture Decision Records |
| [Developer Docs](docs/dev/) | Contributing, module layout, logging design |
| [Engineering Standards](docs/dev/standards/README.md) | Architecture, invariants, decision records, and review gates |

## Terms

- **Plan**: the `plan.toml` blueprint for building one part
- **Part**: the built `.wright.tar.zst` part
- **Folio**: a `<name>.toml` manifest naming a coherent set of plans
- **Assembly**: an informal grouping of plans (a directory of plan directories) processed together
- **Inventory**: the local stock of built part archives on this machine
- **System**: the live machine being maintained

## License

MIT

[Project governance](docs/governance.md)
