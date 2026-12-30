# Pull request benchmarks

The workflow builds the PR and master with the same Rust toolchain, release profile and compiler flags. The `official` baseline is the published dprint release. Its compiler settings may differ. Mise installs dprint and hyperfine. The driver downloads the versioned Wasm plugins listed in `dprint.json.fixture` before timing. The benchmark runs all three on one runner, rotates their order and keeps separate caches. The report compares PR wall time against each baseline with two-sided Welch tests. Treat the results as exploratory, particularly when looking across many scenarios.

## Workloads

- The PR checkout uses five version-pinned Wasm plugins. All tools must agree on the file list. The cold check clears each tool's cache before every sample. Warm check and format use incremental caching.
- Full checks bypass incremental skipping. The native check uses a separate warm cache and sets `KPRINT_WASM_FORMAT_ENGINE=native` for kprint. The large check copies the same inputs ten times outside the checkout.
- Changed-file formatting adds two blank lines to roughly 10% of the files before every sample. The formatter must reproduce the clean output.
- The exec comparison uses a shallow checkout of rust-lang/cargo at the commit in `bench.ts`. Before timing, the published dprint binary runs `dprint add exec` in the Cargo checkout to resolve the latest published exec plugin on each benchmark run. Both tools run the same pinned nightly rustfmt on stdin with the custom root configuration. Two directories containing intentionally invalid Rust fixtures are excluded. The benchmark restores tracked Rust files before every sample and checks a digest of all selected outputs after each run. Setup, restoration and verification are outside the measured interval. The result includes rustfmt execution, process startup and file I/O.

The files in `cargo/` use a `.fixture` suffix so normal discovery in this repository ignores them. Keep the nightly version in both commands, the toolchain fixture and the workflow aligned.

Run the workflow only in a disposable checkout. Its setup formats the corpus and changes local Git settings. To render a downloaded results artifact without running the workloads, use Node 24 or newer.

```sh
node .github/scripts/bench.ts report results comment.md
```
