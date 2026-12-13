# cliptown-cli

Rust CLI for ClipTown. Command-line flags are normalized by [`ORESoftware/flags-2-env`](https://github.com/ORESoftware/flags-2-env) using `.cli-flags.toml`; the Rust core consumes the resulting environment contract.

```bash
bin/cliptown auth login
bin/cliptown clip list --limit=50
bin/cliptown clip add --stdin --pin < deploy-checklist.txt
bin/cliptown clip add --file deploy-checklist.txt
bin/cliptown clip search --query='postgres migration'
bin/cliptown sync pull
bin/cliptown --json doctor
```

Clip additions from stdin, files, and the clipboard enforce a 1 MiB UTF-8 input cap. Oversized input is rejected before queuing; stdin and file reads consume at most 1 MiB + 1 byte.

Clip payload text is intentionally not accepted as a command-line flag, where it
could remain in shell history or process listings. Use `--stdin`, `--file`, or
the explicit `--from-clipboard` mode; exactly one input source is required.
Successful `--json` responses use a versioned `{schema_version, ok, result}`
envelope. Errors use `{schema_version, ok, error}` on standard error and stable
exit codes: 2 for invalid arguments, 3 for configuration, 4 for clipboard
access, 5 for local I/O, and 6 for client/service failures.
The machine-readable contract is published as
[`schemas/cli-envelope.schema.json`](schemas/cli-envelope.schema.json).

The CLI stores refresh/session material in the operating-system keyring. It never writes the account master key or plaintext clip history into config files. Clipboard reads require an explicit `clip add --from-clipboard` command.

CI resolves the merged `main` branches of `cliptown-clients` and `cliptown-interfaces`, validates one cross-platform `Cargo.lock` on Linux, macOS, and Windows, and audits the default project `.cli-flags.toml` through the pinned `flags2env` source build. The compatibility run includes the additive DEN-42 device, recovery, and encrypted-object interface models without enabling unfinished auth or cryptographic operations.

## Environment secrets

Secrets live in this repo **encrypted** with [sops](https://github.com/getsops/sops) + [age](https://github.com/FiloSottile/age):
`env/enc/<dev|prod>.env.enc` is committed; `just env-use <name>` decrypts it to
`env/dec/<name>.env` (gitignored, mode 0600) and symlinks `./.env` to it. The
Nix dev shell provides the tooling, `just env-audit` runs keyless in CI, and
containers decrypt at `docker run` — never at build. See [`env/README.md`](env/README.md).

## Local storage: `cliptown-storage`

Inspection-only recovery for v2 local history without starting the app.

```bash
cargo run --release --bin cliptown-storage -- locate
cargo run --release --bin cliptown-storage -- stats
cargo run --release --bin cliptown-storage -- prune --max-gb 2 --max-items 1000
cargo run --release --bin cliptown-storage -- legacy
cargo run --release --bin cliptown-storage -- vacuum
```

All mutation requests (including `--apply` and `--force`) fail closed until a
shared application lifetime lock, authenticated exact durable receipts, and
complete legacy-import evidence are implemented. Local hash equality alone is
not proof of durable backup. The conditional prune preview filters protected
rows from the older app policy; it is not a complete safe plan and is not
authorization to delete. All legacy originals are preserved. Output is metadata
only, not clipping content.
