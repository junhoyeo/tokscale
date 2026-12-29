# Releasing the Tokscale CLI

The [Publish workflow](../.github/workflows/publish-cli.yml) publishes directly to npm, creates or updates a GitHub Release, and can post to Discord. **Get explicit maintainer authorization before dispatching it, including for a retry.** Merging a PR does not authorize a release.

## Before publishing

1. Confirm the intended PRs are on the default branch, the relevant [checks](../CONTRIBUTING.md#development-setup) pass, and no release blockers remain.
2. Check the current version in [the CLI manifest](../packages/cli/package.json). Run `make check/versions` from the repository root to verify that the Rust and npm versions match.
3. Choose the version with the maintainer. Use **patch** for fixes and parser updates to existing clients, **minor** for new clients or substantial features, and **major** for breaking changes.

## Run Publish

In GitHub Actions, choose **Publish → Run workflow** on the default branch. For a normal release, select `bump`, leave `version` blank, and leave `recovery` off. An explicit `version` overrides `bump`; enter a semantic version without the `v` prefix.

The workflow reads the CLI version, updates the Rust workspace, lockfile, and npm manifests together, builds native binaries, and smoke-tests the packages. It checks npm and confirms the branch has not moved before pushing `chore: bump version to X.Y.Z`. **That commit comes before npm publication**, so its presence alone does not mean the release succeeded.

The workflow publishes the platform packages first, then `@tokscale/cli`, then `tokscale`. Stable releases default to `latest`. [Prereleases](../scripts/publish-npm-package.sh) use a separate npm tag, such as `beta` for `X.Y.Z-beta.1`.

## Verify the release

- Confirm that `@tokscale/cli`, its platform packages, and `tokscale` have the expected version on npm. For a stable release, check `bunx tokscale@latest --no-spinner --version`. For a prerelease, use the exact version instead of `latest`.
- Check that `vX.Y.Z` points to the version commit and that the GitHub Release exists. The workflow creates the tag and creates or updates the release after npm publication. Do not create them separately.
- Check the Discord step separately. If `DISCORD_RELEASE_WEBHOOK_URL` is configured, the workflow [posts release notes](../scripts/post-discord-release.sh). A missing webhook skips the post, and a failed post does not fail the release.

## Recover a failed run

First check the failed step, the default branch tip, the tag, and the versions already on npm.

- **Before the version commit:** Fix the failure and recheck the current default branch. If the branch moved, review the new changes before starting a fresh run. Do not use `recovery` for an uncommitted version.
- **After the version commit:** Verify that the default branch still points to that commit, its manifests match, and any existing tag points to it. Run **Publish** with `version` set to that exact version and `recovery` enabled. The workflow [reuses the commit](../scripts/prepare-release-provenance.sh) and skips package versions already on npm. If the branch, manifests, or tag no longer match, stop and resolve the discrepancy with a maintainer.
- **Discord only:** Do not republish packages to retry a notification. Check what was delivered before arranging a separate resend.

## Release notes

[The generator](../scripts/generate-release-notes.ts) builds the centered banner and version heading, the change list with author and PR links, first-time contributor credits when applicable, and the full changelog link. Check the output rather than copying a separate template.

For a maintainer-requested highlight, keep the generated credits and links intact. Use a short subtitle for a flagship feature or a dedicated banner for a spotlight. If several areas changed or the PR titles obscure the user benefit, add a few concise bullets before **What's Changed**. Omit draft release issues. A recovery run can overwrite manual edits.
