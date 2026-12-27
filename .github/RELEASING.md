# Releasing Starshard

## One-time setup

Configure the GitHub `release` environment to allow only version tags. Consider
requiring reviewer approval. In the crate's [Trusted Publishing](https://crates.io/docs/trusted-publishing)
settings, add a GitHub publisher with these values.

| Field | Value |
| --- | --- |
| Repository owner | `houseme` |
| Repository name | `starshard` |
| Workflow filename | `release.yml` |
| Environment name | `release` |

Only the publish job requests a short-lived crates.io token through
[GitHub OIDC](https://github.com/rust-lang/crates-io-auth-action).
There is no fallback to a stored registry token.

## Publish a version

1. Update `Cargo.toml`, `Cargo.lock`, the `## [X.Y.Z]` entry in `CHANGELOG.md`
   and the website. Merge the release commit into `main`.
2. Run `gh workflow run release.yml --ref main` to rehearse the tests, packaging
   and Cargo dry run. This does not exercise OIDC or create a GitHub Release.
3. Once the checks pass, push one tag matching the crate version at the tested
   commit. Use `X.Y.Z` by convention. A leading `v` is also accepted.
4. Check the [Release run](https://github.com/houseme/starshard/actions/workflows/release.yml).
   After verification and publication, the workflow checks the registry archive's
   checksum and source commit, then attaches that archive to a GitHub Release
   with notes from the tagged changelog. Pre-release versions are marked accordingly.

## Recover a missing GitHub Release

For an existing tag already published on crates.io, run
`gh workflow run release.yml --ref main -f tag=3.0.0` with the desired tag.
This only syncs GitHub. It leaves published releases untouched and stops for
manual review if a draft exists. Never move a published tag to retry a release.
