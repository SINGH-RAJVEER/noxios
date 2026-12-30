# AGENTS.md

- Always use the devenv shell environment to begin work in the environment and add any packages as needed into the shell.
- For an existing crate, each release bump increments the patch version by exactly one, or `0.0.1`
- Push only to `dev` unless told otherwise. Every merge into `main` makes a release; run `just release-bump` on `dev` before opening that pull request.
