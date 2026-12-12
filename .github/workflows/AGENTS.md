# Workflow sources

Only files beginning with `# Generated from xtask::workflows::` are regenerated. For those, edit the matching module under `tooling/xtask/src/tasks/workflows/`. Other workflows here are maintained directly.

From the repository root, `cargo xtask workflows` replaces generated files here and in `extensions/workflows/`. Check both diffs. Use `cargo xtask check-workflows` for read-only validation.
