# wright

A source-first package manager for Linux.

A repository maintains plans. A plan describes how to build one or more
installable packages. Wright can build them locally or obtain them from a
verified binary release. Both paths use the same installed registry,
file ownership checks and recovery machinery.

Use `wright info NAME --source` to see where an installed package came from.
Preview a change of build location with `wright switch --source NAME -n`
or `wright switch --binary NAME -n`. See the
[distribution model](docs/explanation/distribution-model.md) and
[repository setup](docs/how-to/sync-repositories.md).

## Features

- Declarative TOML plans
- Sandboxed builds via Linux namespaces and OverlayFS
- Transactional install / upgrade / remove
- Local package inventory for reuse and rollback
- Source-first maintenance through wave-aware `wright install`
- Declarative local and remote plan repositories via `[[repos]]` and pure-Rust `wright sync`
- Target-root provisioning with `wright provision`, including boot contracts and target-context finalize hooks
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

`wright install` drives the full source-first pipeline — fetch, build, package,
install — in one command:

```bash
wright install hello
wright clean --stale
wright list
```

For separated unprivileged build and privileged install, run:
`wright build --package --package-set ./release hello`,
then `sudo wright install --package-set ./release` (or `wright build --package hello` followed by `sudo wright install ./path/to/hello.wright.tar.zst`).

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

- **Plan**: the `plan.toml` blueprint for building one or more packages
- **Package**: the built `.wright.tar.zst` archive (stored under `packages_dir` with `.PKGINFO` metadata)
- **Folio**: a `<name>.toml` manifest naming a coherent set of plans
- **Assembly**: an informal grouping of plans (a directory of plan directories) processed together
- **Inventory**: the local stock of built package archives on this machine
- **System**: the live machine being maintained

## License

MIT

[Project governance](docs/governance.md)
