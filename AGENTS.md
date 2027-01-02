# metrics

<!-- >>> baseline -->
## Shared rules

- Do not commit on `main` or `dev`, except the first commit of a new repository. Work in a worktree on a `feature/` or `fix/` branch off `dev`, or a `hotfix/` branch off `main`.
- Use merge commits only. Merge hotfixes into both `main` and `dev`. Remove merged branches and worktrees.
- Merge into `main` only a commit that passed CI. Contributors who are not code owners use pull requests.
- Use Conventional Commits. Add no AI attribution or contributor credits.
- Run `sh scripts/check.sh` and pass it before pushing.
- Never use `--no-verify`, force-push or `git add -A`.
- Create release or dev release tags only when asked.
- Do not hand-edit `CHANGELOG.md`, files listed in `baseline.lock` or text between baseline markers.
- Update `README.md`, `SPEC.md` and `AGENTS.md` in the same change as the code they describe.
- Keep `AGENTS.md` to direct instructions. Point to documents by path.
- Never commit secrets.
- Read `CHANGELOG.md` and `git log` when you need history.
- Read `SPEC.md`, if present, before changing public behaviour.
- Read `docs/CONVENTIONS.md` before releasing, publishing, adding a dependency, or changing licensing, badges or repository settings.

### Node

- Use TypeScript in strict mode, with ESM.
- Use Yarn Berry only.
- Support all Node LTS versions that are not end-of-life.
- Publish only through CI.

### Rust

- Use the latest stable Rust.
- Format with `rustfmt`.
- Treat Clippy warnings as errors.
- Publish nothing to crates.io.
<!-- <<< baseline -->

## Project

Application metrics and tracing. The TypeScript package is in `packages/metrics`, the Rust crate in `crates/metrics`.

- Check: `sh scripts/check.sh`
- One package in `packages/metrics`: `yarn build`, `yarn test`, `yarn lint` there. `test/runtime-neutral.test.ts` needs a build first.
- This repository is public. Put no private names, hostnames, email addresses or local paths in any file or commit message.
- `testdata/vectors/` is shared by both languages. Change behaviour and its vectors together; keep the `_comment` of each file true.
- Test the crate with `cargo test -p pawells-metrics --all-features`. No feature is on by default and each builds alone.
- The crate builds from its own directory. A test that reads files outside it is listed in `exclude` in its `Cargo.toml`.
- Everything in `pawells-metrics` except the `http` feature builds for `wasm32-unknown-unknown`.
- Keep `packages/metrics/src/` free of Node.js and DOM APIs. Reach host globals through `platform.ts` only.
- Record paths never throw, block or grow without bound. Errors and diagnostics carry no values, URLs or headers.
- Keep `src/prometheus*.ts` and `src/units.ts` out of the root entry.

## Read on demand

- `README.md`: before changing installation or usage.
- `packages/metrics/SPEC.md`, `crates/metrics/SPEC.md`: before changing public behaviour.
