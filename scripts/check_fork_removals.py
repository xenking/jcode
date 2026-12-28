#!/usr/bin/env python3
"""Check a committed fork tree for deliberately retired paths and behavior."""

import argparse
from fnmatch import fnmatchcase
from pathlib import Path
import re
import subprocess
import sys
import tomllib


WORKFLOWS = ".github/workflows/"
MERMAID_MANIFEST = "crates/jcode-tui-mermaid/Cargo.toml"
MERMAID_FORK = "https://github.com/xenking/mermaid-rs-renderer.git"
JCODE_WORKFLOWS = {"ci.yml", "release.yml", "selfdev-linux.yml"}
PR_JOBS = {"quality", "build"}
MANUAL_JOBS = {
    "windows-build-test", "windows-arm64-check", "windows-cross-check",
    "powershell-syntax", "setup-friction", "typescript-sdk",
}
PR_CONDITION = "github.repository != 'xenking/jcode' || github.event_name != 'push'"
MANUAL_CONDITION = "github.repository != 'xenking/jcode' || github.event_name == 'workflow_dispatch'"
FORK_CONTENT = {
    "jcode": {
        "readme_header": "# jcode (xenking fork)",
        "retired_cargo_owner": "1jehuang",
        "media_roots": ("assets/demos", "assets/readme", "assets/changelog"),
        "media_files": {
            "assets": "niri-screenshot.png",
            "assets/brand": "jcode-mark*.png",
            "changelog/discord": "*.png",
            "docs": "jcode_reddit_dashboard.png",
        },
    },
    "desktop": {
        "readme_header": "# Jcode Desktop (xenking fork)",
        "retired_cargo_owner": "1jehuang",
        "media_roots": ("assets/changelog",),
        "media_files": {"changelog/discord": "*.png"},
    },
}
DELETIONS = {
    "jcode": (
        ("ci-prune", "c7614da09", {
            WORKFLOWS + "release.yml",
            "scripts/test_post_discord_release.py",
            "tests/test_release_recovery.py",
            "tests/test_verify_public_release.py",
        }),
        ("sponsored-discovery", "c4c8724b2", set()),
        ("telemetry-delivery", "ad3d483fd", set()),
        ("telemetry-facade", "12e9de789", set()),
        ("automatic-setup", "035792212", set()),
        ("swarm-format-owner", "402c31582", set()),
        ("slash-parser-owner", "b1bc37f54", set()),
    ),
    "desktop": (
        ("ci-prune", "c256d495", set()),
        ("session-search-owner", "912bc302", set()),
        ("project-dock", "b13cf36c", set()),
    ),
}


def git(checkout, *args):
    result = subprocess.run(["git", "-C", str(checkout), *args], capture_output=True)
    if result.returncode:
        raise ValueError(f"git {' '.join(args)}: {result.stderr.decode(errors='replace').strip()}")
    return result.stdout.decode("utf-8", errors="surrogateescape")


def deleted_paths(checkout, repo):
    for rule, commit, exceptions in DELETIONS[repo]:
        paths = git(checkout, "diff-tree", "--no-commit-id", "--no-renames",
                    "--diff-filter=D", "--name-only", "-r", "-z", f"{commit}^", commit)
        deleted = set(paths.rstrip("\0").split("\0"))
        if deleted == {""} or not exceptions <= deleted:
            raise ValueError(f"invalid removal evidence: {rule} ({commit})")
        for path in sorted(deleted - exceptions):
            yield rule, path


def check_fork_ci(workflow):
    header, _, jobs_text = workflow.partition("\njobs:\n")
    sections = re.split(r"(?m)^  ([a-z0-9-]+):[ \t]*$", jobs_text)
    jobs = dict(zip(sections[1::2], sections[2::2]))
    problems = []
    if set(jobs) != PR_JOBS | MANUAL_JOBS:
        problems.append("ci-prune: CI job set changed; reconcile the fork routing policy")
    for job in sorted(PR_JOBS & jobs.keys()):
        if f"\n    if: {PR_CONDITION}\n" not in jobs[job]:
            problems.append(f"ci-prune: CI job {job} must stay off fork pushes and run on PR/manual")
    for job in sorted(MANUAL_JOBS & jobs.keys()):
        if f"\n    if: {MANUAL_CONDITION}\n" not in jobs[job]:
            problems.append(f"ci-prune: CI job {job} must run only on fork manual dispatch")
    matrix = jobs.get("build", "")
    if "\n    runs-on: ${{ matrix.os }}\n" not in matrix:
        problems.append("ci-prune: native CI matrix must run on the matching host OS")
    if ("fromJSON(github.repository == 'xenking/jcode' && github.event_name == 'pull_request'" not in matrix
            or "&& '[{\"os\":\"ubuntu-latest\",\"target\":\"x86_64-unknown-linux-gnu\"}]'" not in matrix
            or '"os":"macos-latest"' not in matrix):
        problems.append("ci-prune: fork PR CI must use the Linux-only matrix")
    for trigger in ("push", "pull_request", "workflow_dispatch"):
        if not re.search(rf"(?m)^  {trigger}:\s*$", header):
            problems.append(f"ci-prune: fork CI lost its {trigger} trigger")
    if not re.search(r"(?m)^permissions:\n  contents: read\n\n", header):
        problems.append("ci-prune: CI needs explicit read-only permissions")
    return problems


def retired_media(content, path):
    directory, _, name = path.rpartition("/")
    pattern = content["media_files"].get(directory)
    return (
        any(path == root or path.startswith(root + "/") for root in content["media_roots"])
        or (pattern is not None and fnmatchcase(name, pattern))
    )


def cargo_git_sources(value):
    if isinstance(value, dict):
        if isinstance(url := value.get("git"), str):
            yield url
        if isinstance(source := value.get("source"), str) and source.startswith("git+"):
            yield source.removeprefix("git+")
        if isinstance(deps := value.get("dependencies"), list):
            for dep in deps:
                if isinstance(dep, str) and (match := re.search(r" \(git\+(.+)\)$", dep)):
                    yield match[1]
        if isinstance(patches := value.get("patch"), dict):
            yield from patches
        for item in value.values():
            yield from cargo_git_sources(item)
    elif isinstance(value, list):
        for item in value:
            yield from cargo_git_sources(item)


def retired_cargo_sources(read, paths, owner):
    host = rf"github\.com(?:(?::\d+)?/|:){re.escape(owner)}/"
    for path in sorted(paths):
        if path.rsplit("/", 1)[-1] not in {"Cargo.toml", "Cargo.lock"}:
            continue
        try:
            cargo = tomllib.loads(read(path))
        except tomllib.TOMLDecodeError as exc:
            yield f"fork-cargo-sources: cannot read {path}: {exc}"
            continue
        for url in sorted(set(cargo_git_sources(cargo))):
            if re.match(rf"(?i)(?:[\w+.-]+://)?(?:[^\s/@]+@)?{host}", url):
                yield f"fork-cargo-sources: {path} still names {url}; use a fork and pin its rev"


def check_mermaid_owner(read, paths):
    manifest = tomllib.loads(read(MERMAID_MANIFEST))
    dependencies = manifest.get("dependencies", {})
    form = dependencies.get("form-mermaid")
    if not isinstance(form, dict) or form.get("path") != "../../vendor/form-mermaid":
        yield f"mermaid-form-owner: {MERMAID_MANIFEST} must prefer vendor/form-mermaid for accepted flowcharts"
    if "vendor/form-mermaid/Cargo.toml" not in paths:
        yield "mermaid-form-owner: vendor/form-mermaid is missing"

    fallback = dependencies.get("mermaid-rs-renderer")
    if (not isinstance(fallback, dict) or fallback.get("git") != MERMAID_FORK
            or not re.fullmatch(r"[0-9a-f]{40}", fallback.get("rev", ""))
            or fallback.get("default-features") is not False):
        yield f"mermaid-form-owner: {MERMAID_MANIFEST} must pin the SVG-only fork renderer for diagrams Form refuses"
        return

    enabled = set(manifest.get("features", {}).get("renderer", []))
    if not {"dep:form-mermaid", "dep:mermaid-rs-renderer"} <= enabled:
        yield f"mermaid-form-owner: {MERMAID_MANIFEST} must enable both engines in the renderer feature"

    rev = fallback["rev"]
    lock = tomllib.loads(read("Cargo.lock")) if "Cargo.lock" in paths else {}
    sources = {package.get("source") for package in lock.get("package", [])
               if package["name"] == "mermaid-rs-renderer"}
    if sources != {f"git+{MERMAID_FORK}?rev={rev}#{rev}"}:
        yield "mermaid-form-owner: Cargo.lock must use only the pinned fork renderer for fallback"


def inspect(checkout, repo, tree, retired):
    paths = set(git(checkout, "ls-tree", "-rz", "--name-only", tree).split("\0"))
    problems = [f"{rule}: retired path returned: {path}" for rule, path in retired if path in paths]

    def read(path):
        return git(checkout, "show", f"{tree}:{path}")

    def reject(rule, path, pattern):
        if path in paths and re.search(pattern, read(path), re.MULTILINE):
            problems.append(f"{rule}: retired behavior returned in {path} ({pattern})")

    def require_no_defaults(rule, path, dependency):
        entries = re.findall(rf"(?m)^{dependency}\s*=([^\n]+)", read(path))
        if not entries or any(not re.search(r"\bdefault-features\s*=\s*false\b", ent) for ent in entries):
            problems.append(f"{rule}: keep {dependency} default features disabled in {path}")

    for path in sorted(paths):
        if path.startswith(WORKFLOWS) and path.endswith((".yml", ".yaml")):
            reject("ci-prune", path, r'''^  ["']?schedule["']?\s*:''')

    content = FORK_CONTENT[repo]
    header = content["readme_header"]
    if "README.md" not in paths or read("README.md").splitlines()[:1] != [header]:
        problems.append(f"fork-readme: README.md must start with {header}")
    problems.extend(f"retired-media: retired path returned: {path}"
                    for path in sorted(paths) if retired_media(content, path))
    problems.extend(retired_cargo_sources(read, paths, content["retired_cargo_owner"]))

    if repo == "jcode":
        ci = WORKFLOWS + "ci.yml"
        unexpected = sorted(path for path in paths if path.startswith(WORKFLOWS)
                            and path.endswith((".yml", ".yaml"))
                            and path.removeprefix(WORKFLOWS) not in JCODE_WORKFLOWS)
        problems.extend(f"ci-prune: unexpected fork workflow: {path}" for path in unexpected)
        if ci in paths:
            problems.extend(check_fork_ci(read(ci)))
        else:
            problems.append("ci-prune: live CI workflow is missing")
        reject("ci-prune", WORKFLOWS + "release.yml", r"^  (?:recovery-preflight|build-freebsd):")
        reject("server-share", "src/cli/args.rs", r"^\s*Share\s*[{(]")
        reject("server-share", "crates/jcode-serverless/src/gateway.rs", r"\bmobile_device\b|/v1/mobile/device")
        reject("server-share", "crates/jcode-serverless/src/gateway/capabilities.rs", r"mobile\.device\.v1")
        reject("sponsored-discovery", "crates/jcode-app-core/src/tool/mod.rs", r'"integration_tools"')
        reject("sponsored-discovery", "crates/jcode-config-types/src/lib.rs", r"\bstruct SponsorsConfig\b")

        reject("telemetry-facade", "crates/jcode-telemetry-core/src/lib.rs",
               r"\b(?:std::(?:fs|thread|net|env)|tokio|reqwest|ureq|jcode_storage|jcode_provider_core::blocking)\b|\bfn is_enabled\(\) -> bool \{\s*(?!\s|false\b)")
        reject("telemetry-facade", "crates/jcode-telemetry-core/Cargo.toml",
               r"(?m)^(?:jcode-storage|jcode-logging|jcode-core|jcode-build-meta|uuid|walkdir|chrono|reqwest|ureq|tokio)\b|blocking-http")
        for path in ("scripts/install.sh", "scripts/install_release.sh", "scripts/install.ps1"):
            reject("telemetry-delivery", path, r"\b(?:report_install_funnel|persist_install_conversion_id|telemetry\.jcode\.sh)\b")
        for path in ("scripts/install.sh", "scripts/install_release.sh"):
            reject("automatic-setup", path, r'''^\s*(?:if\s+)?["$][^\n]*\bsetup-hotkey\b''')
        reject("automatic-setup", "crates/jcode-setup-hints/src/lib.rs",
               r"\b(?:install_cli_launch_hints_notice|auto_install_macos_hotkey_listener|reinstall_launch_hotkeys_after_config_change)\b")
        problems.extend(check_mermaid_owner(read, paths))
    else:
        for path in ("crates/jcode-desktop-harness/Cargo.toml", "crates/jcode-desktop-ui/Cargo.toml"):
            require_no_defaults("desktop-provider-owner", path, "jcode-base")
        reject("desktop-provider-owner", "Cargo.lock", r'^name = "aws-sdk-bedrockruntime"$')
        reject("project-dock", "crates/jcode-desktop-ui/src/workspace.rs", r"\brender_project_dock\b")

    return problems


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("repo", choices=DELETIONS)
    parser.add_argument("checkout", type=Path)
    parser.add_argument("ref", nargs="?", default="HEAD")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--deleted-workflows", action="store_true", help="print the known deleted workflow paths")
    mode.add_argument("--staged-retired-media", action="store_true", help="print retired media in the index, NUL-separated")
    args = parser.parse_args()

    try:
        if args.staged_retired_media:
            content = FORK_CONTENT[args.repo]
            paths = set(git(args.checkout, "ls-files", "-z").split("\0"))
            for path in sorted(paths):
                if retired_media(content, path):
                    sys.stdout.buffer.write(path.encode("utf-8", "surrogateescape") + b"\0")
            return 0
        retired = list(deleted_paths(args.checkout, args.repo))
        if args.deleted_workflows:
            for _, path in retired:
                if path.startswith(WORKFLOWS):
                    print(path)
            return 0
        tip = git(args.checkout, "rev-parse", "--verify", "--end-of-options", f"{args.ref}^{{commit}}").strip()
        problems = inspect(args.checkout, args.repo, tip, retired)
    except (ValueError, OSError) as exc:
        print(f"Fork removals: {args.repo}: {exc}", file=sys.stderr)
        return 2

    if problems:
        print(f"Fork removals: {args.repo} {tip[:12]} rejected:\n  " + "\n  ".join(problems), file=sys.stderr)
        return 1
    print(f"Fork removals: {args.repo} {tip[:12]} OK ({len(retired)} retired paths and behavior checks)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
