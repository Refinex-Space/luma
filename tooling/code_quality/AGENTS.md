# Offline analyzer

Run commands from the repository root. The bridge compiles with JDK 17+ targeting Java 17. The bundle pins analyzer and runtime checksums in `components.json` and `runtimes.json`.

After editing Java, rebuild into a separate output directory with `python3 script/prepare-code-quality --offline --output <bundle>` if the artifacts are cached. Preparing a bundle replaces its output directory. On Windows use `py -3` for Python 3.

Run `python3 script/prepare-code-quality --output <bundle> --verify-only` to check the manifest, then `python3 tooling/code_quality/test_engine.py <bundle>` for offline requests. Verification alone does not compile source changes.
