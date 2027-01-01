# Ephemera

- When adding a dependency, experiment, or testing tool, update the development shell in `flake.nix` in the same change. Keep `flake.lock` in sync when inputs change. Document reproduction commands and check them with `nix develop --command` when available. Keep experimental Python dependencies out of the application runtime.
- Use quiet builds, tests and linters. Report only failures or concise summaries.
- Check existing project code first and reuse applicable patterns. Keep local logic inline unless complexity or repeated use warrants extraction. Avoid speculative abstractions and trivial wrappers.
