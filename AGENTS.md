# Agent rules

- Read `CONTRIBUTING.md` before changing code or project structure.
- Treat Direction and Exploration material under `docs/spec/` as design input
  and discussion starters, not implementation checklists or settled source of
  truth.
- Before the first stable release, prioritize architectural coherence over
  changeset size. Sweeping, cross-cutting refactors are acceptable when they
  establish or correct ownership, module, API, and lifecycle boundaries. Split
  concrete responsibilities before temporary coupling becomes the project
  structure, but do not create placeholders for Direction or Exploration work
  recorded under `docs/spec/`.
- Read the relevant skill under `.agents/skills/` before changing Smithay,
  Bevy ECS, rendering, or scene/UI code.

## Commits

- Make atomic commits once a coherent batch of changes is done.
- Keep commit messages short: subject line only, with a body only when it adds
  essential context.
- Never add generated-by or co-author attribution trailers.

## Code

- Prefer high-leverage behavioral integration tests in `tests/*.rs` at real
  boundaries over layer-by-layer unit tests or heuristic mocks.
- Keep tests out of production files: use `tests/*.rs` for public contracts and
  sibling test files (`#[cfg(test)] mod tests;`) when crate-internal invariants
  (FSMs, geometry/math, protocol parsing, security checks) must be tested
  directly. Avoid inline `#[cfg(test)] { ... }` blocks in production modules.
- During architectural refactors, delete or replace tests coupled to obsolete
  internal seams rather than preserving old structure to keep them passing.
- Run the narrowest applicable checks before widening to the full suite.
- Never assume a warning or failure is pre-existing without verifying it.
- Do not build with the release profile unless asked or investigating
  performance.
- Avoid `panic!`, `unreachable!`, `.unwrap()`, unsafe code, and lint ignores in
  production paths.
- Prefer `#[expect(...)]` with a reason over `#[allow(...)]` when a lint must be
  disabled.
- Use descriptive names and top-level imports.
- Prefer [`TypeName`] links in Rust doc comments when rustdoc can resolve them.
- Update dependencies narrowly; do not perform blanket lockfile updates.
