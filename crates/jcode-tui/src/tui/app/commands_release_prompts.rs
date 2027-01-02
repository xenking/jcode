use super::*;

pub(super) fn build_release_prompt(
    fast_preparation: Option<&str>,
    release_instruction: &str,
) -> String {
    let mut prompt = if fast_preparation.is_some() {
        build_commit_push_prompt()
    } else {
        let mut prompt = String::from(
            "Check for a matching unfinished release first. If resuming, reuse its verified metadata SHA and version in a clean worktree, skip the bump and push, and resume the driver below. For a new release on main/master, make logical source commits but push them together with the metadata in one normal push to avoid duplicate CI runs. ",
        );
        prompt.push_str(&build_commit_prompt());
        prompt
    };
    prompt.push(' ');
    prompt.push_str("Then cut a release. Find the last published release tag (gh release list --exclude-drafts --exclude-pre-releases, or git describe --tags --abbrev=0 if no draft tags exist) and review everything that changed since it to pick the semver bump: patch for fixes and small internal changes, minor for new features, major only for breaking changes. ");
    if let Some(preparation) = fast_preparation {
        prompt.push_str(preparation);
        prompt.push(' ');
    }
    prompt.push_str("Bump the version in the root Cargo.toml, refresh Cargo.lock with `cargo metadata --format-version 1 > /dev/null`, and review its diff. Write the text-only changelog entry changelog/v<version>.json following changelog/README.md and update changelog/index.json. Describe user-visible changes and skip internal changes. Keep any existing changelog/discord/v<version>.json in sync with the notes without image attachments. ");
    if fast_preparation.is_some() {
        prompt.push_str(
            "Run `python3 -m unittest scripts/test_post_discord_release.py` before committing. ",
        );
    } else {
        prompt.push_str("Run `python3 scripts/remote_release.py preflight` before committing metadata. Fix actionable failures in scope and rerun the checks without weakening gates or including unrelated edits. ");
    }
    prompt.push_str("Commit the version bump together with the changelog entry as one release-metadata commit, and push. Stop on push failure. ");
    prompt.push_str("Record the exact SHA of the pushed release-metadata commit on main/master. Before invoking a tagging or staging release helper (including scripts/quick-release.sh), wait for repository CI on that exact SHA to complete successfully and verify every mandatory check and job is green. Recheck that HEAD still matches that SHA and the worktree is clean. Never tag on missing, pending, skipped, cancelled, or failed checks. Wait through indexing and pending checks, do not treat them as failures. Stop on unsuccessful checks or an expired wait and diagnose the exact run. Never bypass CI prerequisites with flags, environment variables, manual tag pushes, or direct release publication. ");
    prompt.push_str(release_instruction);
    prompt.push_str(" Keep fast artifacts stage-only on a draft. Wait for the release workflow to finish full publication, then verify every required platform asset, signatures, checksums, published release downloads, and installer smoke checks before reporting success. Distinguish staging or a triggered workflow from completed publication. Do not force-push or move existing tags. ");
    prompt.push_str("Report the new version, the commits created, the exact-SHA CI result, the tag push, and the verified release status.");
    prompt
}

pub(in crate::tui::app) fn build_fast_release_prompt() -> String {
    build_release_prompt(
        Some(
            "Only after pushing the current source commit and verifying successful exact-SHA CI, and before editing Cargo.toml or the changelog for the version bump, run scripts/quick-release.sh --prepare-fast v<version>. It must refresh the warm target/selfdev cache for the Linux x86_64 binary while the existing Cargo version is unchanged and record the prepared commit.",
        ),
        "Then run scripts/quick-release.sh --fast-local v<version> only after the pushed release-metadata exact-SHA CI gate is green. It must wrap the prepared selfdev binary with the release identity and stage that Linux asset on a draft release only, never publish immediately. Let the release workflow replace it with the portable Linux artifact while adding macOS, Windows, FreeBSD, signatures, and final checksums before publication. Do not run the separate local macOS cross-build. If preparation is stale or the release-metadata commit contains code changes, stop instead of staging a binary that differs from the tag.",
    )
}

pub(in crate::tui::app) fn build_fast_macos_release_prompt() -> String {
    build_release_prompt(
        Some(
            "Only after pushing the current source commit and verifying successful exact-SHA CI, and before editing Cargo.toml or the changelog for the version bump, run scripts/quick-release.sh --prepare-fast-macos v<version>. It must cross-build and record the macOS arm64 binary with the future release identity while the release metadata is still unchanged.",
        ),
        "Then run scripts/quick-release.sh --fast-macos-local v<version> only after the pushed release-metadata exact-SHA CI gate is green. It must validate and stage the prepared macOS arm64 asset on a draft release only, never publish immediately. Let the release workflow replace it with the signoff artifact and add macOS Intel, Linux, Windows, FreeBSD, signatures, and final checksums before publication. If preparation is stale or the release-metadata commit contains code changes, stop instead of staging a binary that differs from the tag.",
    )
}

pub(in crate::tui::app) fn build_merge_remote_release_prompt() -> String {
    format!(
        "Merge the current branch and then cut a remote release from the destination branch. Execute these two phases in order. \
        Phase 1 (merge only, no push or release): {} \
        Gate: proceed to Phase 2 only after Phase 1 successfully merges the source and all post-merge validation passes, \
        HEAD is attached to the selected destination, the worktree is clean, and the recorded source commit is an ancestor of HEAD. \
        If Phase 1 stops for any reason (including already being on the destination branch), has conflicts, fails validation, \
        or needs clarification, stop the entire workflow without pushing, tagging, or releasing. \
        The no-push rule and nothing-pushed report above apply to Phase 1 only. \
        Phase 2 (remote release): stay on the verified destination branch and release its merged HEAD, never the original feature branch. \
        Do not auto-commit any unexpected work that appears between phases. Stop if the destination branch or HEAD changes unexpectedly. \
        Stop on any push failure before creating a tag or triggering a release. {} \
        Finally report the merge source and destination, validation results, release version, push result, and remote release status. \
        Distinguish a triggered remote workflow from a completed publication.",
        build_merge_prompt(),
        build_remote_release_prompt(),
    )
}

pub(in crate::tui::app) fn build_remote_release_prompt() -> String {
    let jcode_release = build_release_prompt(
        None,
        "On the xenking fork, request the manual CI workflow for a branch pointing at the exact metadata SHA. After it succeeds, run scripts/quick-release.sh --remote --source-commit <full-metadata-sha> v<version>. Do not build locally. Follow the original tag workflow through publication. If interrupted, resume with the same tag and SHA. Never move or recreate an existing tag.",
    );
    format!(
        "First identify the repository in the current working directory from its git remote, release documentation, package manifests, existing tags, and CI workflows. Only use the following Jcode-specific procedure when this is the Jcode self-development repository and both scripts/remote_release.py and scripts/quick-release.sh exist: {jcode_release} Otherwise, use the repository's own established release conventions. Inspect its release documentation, workflows, scripts, manifests, tag format, and recent releases before changing anything. Make logical commits for current work without disturbing unrelated changes and push them normally. Determine the next version from this repository's versioning scheme and user-visible changes, update only the version files and changelog formats it actually uses, validate the metadata, commit and push it, verify successful exact-SHA CI with every mandatory job green for that pushed release-metadata commit, waiting through pending checks, then trigger the repository's documented remote release mechanism. Wait for full publication and verify published downloads and installer smoke checks before claiming success. Prefer a tag-triggered or workflow-dispatch CI release that performs builds and publication remotely. Do not assume the project uses Cargo, changelog JSON, v-prefixed tags, or scripts/quick-release.sh. Do not build release artifacts locally unless this repository explicitly requires it and no remote release path exists. Never force-push, move an existing tag, bypass remote release gates, or invent a release process. Report the detected release convention, version, commits, tag or workflow invocation, and remote release status."
    )
}
