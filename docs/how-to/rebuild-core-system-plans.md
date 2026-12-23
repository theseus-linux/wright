# How to Rebuild Core System Plans

When you need to update the core toolchain (binutils, gcc, glibc, linux, or
linux-api-headers) — whether for a security patch or a major version upgrade —
you must rebuild the affected plans in a specific order. Rebuilding out of
order produces binaries that link against the old runtime.

## Required rebuild order

Run `wright upgrade` for each plan in this exact sequence (use `--force --no-rdeps` when forcing a same-version rebuild so each step runs in the order you control; per [ADR-0065](../adr/0065-strict-install-upgrade-boundary-and-rdeps-opt-out.md), `wright install` skips or rejects already-installed plans). Do not skip steps.

1. **binutils** — assembler, linker, and ELF tools.
2. **gcc** — compiler and runtime libraries. Needs the new binutils.
3. **glibc** — C library and dynamic linker. Needs the new gcc.
4. **linux-api-headers** — kernel UAPI headers. Must match the kernel you will
   build next.
5. **linux** — the kernel itself. Needs the new headers and compiler.
6. **everything else** — userland packages, libraries, and applications. They
   must be rebuilt against the new glibc and gcc runtime.

## Why the order matters

- **binutils first**: `ld` and `as` are used by every later compile step. If you
  rebuild gcc with an old linker, the resulting compiler may produce incorrect
  relocations when it is later used to build glibc.
- **gcc before glibc**: glibc contains assembly and inline code that is compiled
  by gcc. You want the compiler that builds glibc to be the same compiler that
  will later build userland, so ABI assumptions match.
- **glibc before userland**: Every userland binary links against `libc.so` and
  `ld-linux.so`. If you rebuild an application against an old glibc, it may
  pick up the vulnerable runtime at link time or load the old `ld-linux` at
  runtime.
- **headers before kernel**: The kernel build uses `linux-api-headers` to
  validate system-call tables and UAPI constants. Mismatched headers produce
  kernel modules that refuse to load.
- **kernel before userland**: Some userland tools (e.g. `perf`, `iptables`,
  `wireguard-tools`) compile against kernel-internal headers or expect
  `uname -r` to match the running kernel.

## One-shot command

If you keep the toolchain plans in a dedicated directory, you can run the
sequence in a single shell loop:

```bash
for plan in binutils gcc glibc linux-api-headers linux; do
    wright upgrade --force --no-rdeps "$plan"
done

# After the toolchain is updated, rebuild the rest of the system.
wright upgrade --force --no-rdeps $(wright list --plan-only | grep -v -E '^(binutils|gcc|glibc|linux-api-headers|linux)$')
```

Wright's `upgrade` command replaces the old parts produced by each plan and
deploys the new ones, retiring any dropped outputs atomically because the
database tracks which `plan_name` each installed part belongs to.

## Verifying the update

After the rebuild finishes, confirm that the running system uses the new
binaries:

```bash
wright list --long | grep -E '(binutils|gcc|glibc|linux)'
ldd --version          # shows glibc version
uname -r               # shows kernel version
```

If any plan fails to build, fix the failure before continuing. Do not proceed
with the next plan in the chain until the current one succeeds.
