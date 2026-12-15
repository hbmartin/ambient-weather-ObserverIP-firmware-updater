- Before comitting, run the CI check suite:
  ```bash
  cargo fmt --all -- --check
  cargo clippy --all-targets -- -D warnings
  cargo test
  ```
- Tests passing alone is not the release bar; clippy with `-D warnings` must pass.
- Actively maintain the project's domain model in GLOSSARY.md
- Never modify, make requests to, or otherwise interact with a real device unless the user explicitly asks
- Never make assuptions, always use the first party reference apps. If you cannot resolve the ambiguity, stop and ask the user what to do.
