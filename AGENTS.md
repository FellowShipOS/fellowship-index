# Repository guidance

**fellowship-index** is the file index behind FellowshipOS's file search:
the `fellowship-indexd` service and the `fellowship-index` crate it is built
on. The plan and Chris's decisions are in fellowship-desktop's
`docs/file-index-plan.md`.

- This repository builds and tests on its own. Never make a build, test or CI
  step here need a fellowship-desktop checkout, which is private.
- Search must never quietly miss a file: whatever the index doesn't cover is
  named in the answer. `tests/index.rs` compares it with walking the folders;
  keep that passing.
- Nothing may log a file's name, a folder or a search.
- `main` is the one long-lived branch. One commit, one area, with the area as
  the subject's prefix (`index:`, `service:`, `docs:`).
- `Cargo.lock` is committed and builds use `--locked`.

Before work: check `git status --short --branch`, fetch `origin`, and compare
with `origin/main`. Preserve local work; no destructive resets or force-pushes.

Bring new features and policy changes to Chris before starting them.
