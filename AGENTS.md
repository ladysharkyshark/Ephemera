# Ephemera

- Read [PLAN.md](PLAN.md) before making changes. Follow its design decisions and check the implementation and tests against them before committing. Do not let assumptions from experiments override those decisions.
- Dependencies already chosen in `PLAN.md` are approved. Ask before adding other dependencies.
- When adding a dependency, experiment, or testing tool, update the development shell in `flake.nix` in the same change. Keep `flake.lock` in sync when inputs change. Document reproduction commands and check them with `nix develop --command` when available. Keep experimental Python dependencies out of the application runtime.
- Use quiet builds, tests and linters. Report only failures or concise summaries.
- Write failing regression tests before implementing fixes or behavior changes (TDD) and verify they fail for the expected reason first, so tests are proven to prevent regressions.
- Check existing project code first and reuse applicable patterns. Keep local logic inline unless complexity or repeated use warrants extraction. Avoid speculative abstractions and trivial wrappers.
