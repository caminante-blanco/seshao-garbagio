# seshao-garbagio

Throwaway proof-of-concept server and minimal `seshao-lang` evaluator supporting:

- **HTTP (HTML)** on `127.0.0.1:8080`
- **Gopher (RFC 1436)** on `127.0.0.1:7070`
- **Finger (RFC 1288)** on `127.0.0.1:7979`
- **Spartan** on `127.0.0.1:3000`
- **Gemini (TLS 1.2+)** on `127.0.0.1:1965`
- **ANSI / Telnet-style TCP** on `127.0.0.1:2323` (interactive numbered links)
- **SSH (ANSI)** on `127.0.0.1:2222` (anonymous read-only interactive session)

See [`SPEC.md`](./SPEC.md) for the bare-minimum language specification.

## Run

Site content lives in a separate repository ([`seshao-site`](https://github.com/caminante-blanco/seshao-site)); `config.toml` expects it cloned as a sibling directory (`../seshao-site`).

```bash
cargo run --bin seshao-garbagio -- config.toml
```

## Emacs Tree-sitter & LSP

The compiled grammar (`libtree-sitter-seshao.so`), queries, Emacs major mode, and LSP server (`seshao-lsp`) are included.

Add to your Emacs config (and put `target/debug/seshao-lsp` or `target/release/seshao-lsp` on `PATH`, or customize `seshao-lsp-command`):

```elisp
(add-to-list 'load-path "/path/to/seshao-garbagio/emacs")
(add-to-list 'treesit-extra-load-path "/path/to/seshao-garbagio/tree-sitter-seshao")
(require 'seshao-ts-mode)
;; Optional: start LSP automatically with Eglot
(add-hook 'seshao-ts-mode-hook #'eglot-ensure)
```

`seshao-lsp` supports diagnostics (parse + eval errors with upstream `defs.seshao`), hover docs, completions, go-to-definition, and document symbols over stdio JSON-RPC 2.0.

## Interactive Side-by-Side Preview

```bash
# Opens HTTP in browser + full tmux windows (gopher, gemini, finger, spartan, telnet, ssh)
./scripts/preview.sh /

# Non-interactive snapshot of all 5 protocols
./scripts/preview.sh --dump /
```

## Server Notes

- **Canonical link tags:** HTML documents emit `<link rel="canonical" href="...">` pointing to the unwrapped canonical URL when `public_host` is configured (e.g., `/s/index?with=dark-mode` → `https://<public_host>/`).
  - **Note (FYI):** This may interfere with downstream functionality if a `?with=` wrapper is ever used for distinct content that should be indexed separately.
- **Conditional HTTPS upgrade (`Upgrade-Insecure-Requests: 1`):** When HTTPS is active, HTTP requests targeting `public_host` (or `www.<public_host>`) that send `Upgrade-Insecure-Requests: 1` receive a single-hop `307 Temporary Redirect` to `https://<public_host><path>` with `Vary: Upgrade-Insecure-Requests`. Plain HTTP/retro clients, ACME HTTP-01 challenges, and direct-IP requests (without matching `Host`) continue to be served natively over HTTP with no redirect.
- **Finger level linearization** (server rendering choice, not part of `SPEC.md`): requesting `/` or a directory path (e.g., `/sub/`) linearizes all `.seshao` posts directly at that level in reverse chronological order (`:-created-at`, newest first) and appends links to nested subdirectories. Finger output strips ANSI CSI sequences and C0/DEL control characters.
- **In-memory feeds** (zero on-disk state): `build_site()` generates `/atom.xml` (Atom 1.0), `/rss.xml` (RSS 2.0), `/feed.json` (JSON Feed 1.1), and `/feed.gmi` (Gemfeed) at root and every ancestor directory with dated (`:-created-at`) posts, sorted by parsed UTC epoch. Entries use RFC 4151 `tag:<host>,<date>:<id>:v<major>` IDs when `:-id` is set (`:-version` defaults to `v1`); duplicate `:-id` values fail the build as a `seshao-garbagio`-specific linter.
- **Docker build cache:** `Dockerfile` uses BuildKit cache mounts for Cargo registry/git/target so incremental rebuilds only recompile changed crates.
- **Request logging cap (`MAX_LOG_LEN`):** `sanitize_log` caps single-field log values at `15 KiB` (and `7.5 KiB` per field on multi-field SSH `auth_password` / `auth_publickey` lines) so every log line stays under Docker's `16 KiB` `journald` chunk limit.

## Quick Smoke Tests

```bash
# HTTP / HTML
curl -s http://127.0.0.1:8080/

# Gopher
printf '/\r\n' | nc 127.0.0.1 7070

# Finger
printf '\r\n' | nc 127.0.0.1 7979

# Spartan
printf '127.0.0.1 / 0\r\n' | nc 127.0.0.1 3000

# Gemini (self-signed dev cert)
printf 'gemini://127.0.0.1:1965/\r\n' | openssl s_client -quiet -connect 127.0.0.1:1965 2>/dev/null
```

## Tests

```bash
cargo test
```
