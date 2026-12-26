# modula-rs
Crate to compute how modular is your Rust code.

## Review a change

```sh
cargo modula --workspace --base origin/main
```

reports the cycles between modules a branch closes and the items it leaves more visible than their users need.

A comment above an item, such as `// modula: allow(new-cycle)` or `// modula: allow(over-exposed)`, accepts the findings inside it.

A `.modula.toml` in the project or above it sets each rule to `deny`, `warn` or `allow`. These are the defaults.

```toml
[rules]
new-cycle = "deny"
over-exposed = "warn"
```

The GitHub Action posts the same findings as a review.

```yaml
on: pull_request
permissions:
  contents: read
  pull-requests: write
jobs:
  modula:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: LucaCappelletti94/modula-rs@main
        with:
          pr-number: ${{ github.event.pull_request.number }}
```

A pull request from a fork gets a read-only token. Run `mode: prepare` there, upload its `payload` directory, and run `mode: post` on it from a `workflow_run` workflow.
