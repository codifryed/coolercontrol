# CoolerControl Release Process

This is the basic template for how releases are done. Many of the standard tasks are handled using
our Makefile and some scripts. Each step must be completed successfully before moving on to the next
one.

1. Test the Fedora Builds
   1. Do this before anything else: our own pipeline does not build on Fedora, and a fix is still an
      ordinary commit at this point.
   2. Once everything for the release is on `main`, including the `DEPRECATIONS.md` removals of step
      3, and its pipeline's `prerelease_source` job has passed, rebuild `coolercontrold` and
      `coolercontrol` in the
      [CoolerControl-git](https://copr.fedorainfracloud.org/coprs/codifryed/CoolerControl-git/) Copr
      project. They build the source tarballs that job uploads for `main`.
   3. If a build fails, fix it here or in the specs and rebuild. The specs are in
      [fedora-spec](https://gitlab.com/coolercontrol/fedora-spec); a fix to its `git/` specs usually
      belongs in its release specs and in [obs-spec](https://gitlab.com/coolercontrol/obs-spec) too.

2. Update Changelog
   1. We use [this changelog format](https://keepachangelog.com/en/1.0.0/)
   2. Add a new version
   3. Add necessary subheadings: Added, Changed, Deprecated, Removed, Fixed, Security, Dependency
      Updates
   4. Format changelog appropriately

3. Create Release Tag and Commit and Build Release Artifacts
   1. Verify Milestone exists for the to-be-released version in GitLab
   2. All commits and tags are to be signed. Make sure your PGP keys are setup.
   3. Check `DEPRECATIONS.md`: remove any shim or deprecated input whose Remove version is at or
      below the version being released, along with its registry row.
   4. In CoolerControl Repo root directory
      1. IF version needs to be increase again (from post-release) run `make bump`
      2. without argument for a quick patch update 1.0.0 -> 1.0.1
      3. with 'v' argument to specify a version
         1. `v=minor`, `v=major`, `v=patch`
         2. for ex: `make bump v=minor` 1.0.0 -> 1.1.0
      4. run `make release`
      5. check the diff that the changes are correct
      6. run `make push-release`. It pushes the Release commit, waits for that commit's rehearsal
         pipeline to pass, then pushes the tag. The rehearsal runs every test and build but
         publishes nothing.
         - It needs `GITLAB_TOKEN`. See [release tokens](#reference-release-tokens).
         - To run the tests on this machine first, use `make prerelease-local`.
         - If the rehearsal fails, the tag is still only on this machine. Delete it with
           `git tag -d X.Y.Z`, push the fix, then run `make release` and `make push-release` again.
      7. make sure the tag pipeline completes successfully. It only checks that its commit was
         rehearsed, then publishes the rehearsed builds, so a failed job can be retried without
         retagging. The rehearsal's builds expire 5 days after it ran: retry before then, or the
         release has to be rehearsed again.
      8. check that the release notes look correct (gitlab -> Deployment -> Releases)
      9. close the current Milestone
      10. create the next release milestone (can easily change the milestone name/version later)
   5. Apt Repo: Verify amd and arm package uploads were successful.
   6. Copr: in the `fedora-spec` repo run `make update`, review the diff, commit and push, then make
      sure both packages build in the
      [CoolerControl](https://copr.fedorainfracloud.org/coprs/codifryed/CoolerControl/) project.
   7. OBS: do the same in the `obs-spec` repo, then make sure both packages build in
      [home:codifryed](https://build.opensuse.org/project/show/home:codifryed).
   8. Merge any website changes to be made.

4. Update OpenAPI specification
   1. Nothing to do in this repo: `make bump` regenerates `openapi/openapi.json` (the spec stamps
      the daemon version) and `make release` commits it. A daemon test fails when the file is stale.
   2. To regenerate it by hand at any time, run `make openapi`. It needs no running daemon and no
      root, since the spec is generated from the daemon's route table.
   3. Publish it on the website once the released daemon is installed: in the `coolercontrol-docs`
      repo, run `npm run sync:openapi`. It writes the installed `coolercontrold`'s spec (or that of
      the binary `COOLERCONTROLD` points to) to `src/public/openapi/openapi.json`; commit that file
      there.

5. NixOS Release
   1. You need Nix package manager setup on your system.
   2. Update the fork of the repo: https://github.com/NixOS/nixpkgs
   3. `cd nixpkgs`
   4. Create new branch: `coolercontrol.*`
   5. Edit the release version: `vi pkgs/applications/system/coolercontrol/default.nix` and remove
      the hash from that file to force a new source download
   6. (If not NixOS) Setup the store:
      - `sudo mkdir -p /nix`
      - `sudo mount --bind ~/.local/share/nix/root/nix /nix`
   7. Build the packages, replacing the Hashes where appropriate:
      `nix --extra-experimental-features nix-command build -f . coolercontrol -L`
      `nixpkgs-review wip`
   8. Run the built binaries (in a root-less install):
      - `sudo ./result-1/bin/coolercontrold`
      - `./result/bin/coolercontrol --disable-gpu` -- doesn't work on a non-native NixOS
   9. Commit changes with message: `coolercontrol: 4.1.0 -> 4.3.0`
   10. Open a PR at https://github.com/NixOS/nixpkgs/ `coolercontrol: 4.0.1 -> 4.1.0`
   11. Note: if you ever need to fix the local nix store: To rebuild ignoring the binary cache for
       that derivation: `--rebuild`. To force a fresh evaluation: `--no-eval-cache`.
       `sudo nix-store --verify --check-contents --repair` or to clear out garbage:
       `nix-collect-garbage -d`

6. Post Release
   1. Run `make bump`
   2. without argument for a quick patch update 1.0.0 -> 1.0.1
   3. After a release we just want to at least bump the source version by a patch number, for
      clarity when testing. We can increase it later for the next release.
   4. Update all depdencies - allows us a good amount of testing before the next release.

## Reference: release tokens

- `GITLAB_TOKEN`, on your machine: a token with the `read_api` scope. `make push-release` uses it to
  watch the rehearsal.
- `RELEASE_READ_TOKEN`, a masked and protected CI variable: the tag pipeline uses it to check that
  the rehearsal passed and to fetch its builds. Every `main` and tag job can read it, so use a
  project access token, not a personal one, with the Reporter role, only the `read_api` scope, and
  an expiry date. Tags must be protected, or their pipelines do not get the variable.
- `DH_REGISTRY_PASSWORD`, a CI variable: a Docker Hub personal access token with Read, Write, Delete
  permission. The tag pipeline deletes the rehearsal's staging image tag, which needs Delete.

## Reference: steps `make bump` now does

These were manual steps before `make bump` and `make release` took them over. They are kept for
reference only.

1. Update App Metadata
   1. Update `metadata/org.coolercontrol.CoolerControl.metainfo.xml`
      1. with new Release version and date
      2. plus any changes to screenshots and/or description

2. Update Packaging Settings
   1. Update `packaging/debian/changelog`
      1. Add a whole new section at the beginning with top version and changelog entry

<!--Test-->
