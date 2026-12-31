# Working on Verve

Run commands from the repository root. Use the [testing guide](docs/testing.md)
to select the suites that cover your change.

## Browser performance

Include the signed-out [GitHub homepage](https://github.com/) in every browser
performance comparison, alongside tests for the feature you changed. The homepage
exercises CSS matching, DOM updates, and animations that run after page load.

```sh
python -B scripts/browser-bench/github_home.py
```

- Keep both runs as described in the [benchmark guide](scripts/browser-bench/README.md).
  Use `--label before` for the baseline and `--label after --baseline before`
  for the comparison. Choose fresh labels for each pair.
- Report the first visit and the repeat visit in the same browser host separately.
  Check both builds against the same offline fixture to isolate engine changes.
- If the network is unavailable, run with `--offline` using a saved fixture.
  Record which live measurements are missing and whether a fixture was available.
- A single slow live run cannot establish a regression. If you trace a slowdown
  to the engine, fix the responsible module and repeat the comparison.

## Browser window tests

Use Rune for routine full-window screenshots. This command opens the offline
demo, waits up to 30 seconds for visible pages to load, and captures the window.

```sh
cargo browser-window --demo --cpu --snap target/window.png
```

For interaction tests, use Rune scripts and control keys. Run
`.\scripts\test.ps1 browser window` in PowerShell or
`bash scripts/test.sh browser window` in Bash. Keep GPUI tests for GPUI-specific
controls and native window tests for platform behavior.
