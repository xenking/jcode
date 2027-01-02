# Optional workspace requests in Harness API 1.37

## Owner devices

On Unix, a trusted owner device with full Iroh access may use Git and save files in the working directory of each confirmed chat. Zeron requests the same access on its SSH stdio command with `JCODE_HARNESS_OWNER_STDIO=1`. The SSH SDK option `owner_workspaces` defaults to false. Keep the variable out of login profiles. The server must support these requests.

The server derives the directory from the attached session and verifies the on-disk record. The client supplies only a session ID and relative paths. Each attachment pins its own directory handles on first use, clears them on a new attachment and rejects operations during attach or detach. The handshake announces available operations. The session policy and checkout determine which can run. Read-only workers may inspect changes but cannot replace files or change the Git index, even with an unrestricted tool list. Inspection-only peers cannot use workspace requests. Generic bridges and the local socket have no automatic grants.

## Explicitly scoped bridges

Setting any Git or edit variable below, including `JCODE_HARNESS_GIT_MODE`, overrides automatic owner access for the bridge. Only the configured sessions and capabilities can then be used, even on owner devices. Incomplete pairs do not grant access. Use a dedicated bridge with trusted full-access clients.

Set `JCODE_HOME` explicitly for the bridge. Configure only the rows you intend to enable before starting it.

| Capability | Session ID | Absolute canonical work directory |
| --- | --- | --- |
| `session_git_head_v1` | `JCODE_HARNESS_GIT_SESSION` | `JCODE_HARNESS_GIT_ROOT` |
| `session_file_replace_v1` | `JCODE_HARNESS_EDIT_SESSION` | `JCODE_HARNESS_EDIT_ROOT` |

Replace both values in a row with the session owner's approved ID and directory. Avoid global shell profiles. To revoke a grant, retire that bridge and start it without the relevant pair. The bridge pins directory handles at first handshake. A pending attachment, changed session record, symlink, renamed checkout or operation outside the granted directory fails closed. The session record must be an owned regular file up to 32 MiB. Its `id` and `working_dir` must match the grant. The edit directory and `JCODE_HOME` must be disjoint. Read-only sessions and sessions whose tool policy excludes both `edit` and `write` cannot receive file replacements.

## Read HEAD

After a confirmed attachment, use Rust `client.session_git_head(session_id)` or TypeScript `client.sessionGitHead(sessionId)`. The only request argument is the session ID. A successful reply contains the local branch or `null` for detached HEAD, plus the full object ID. On an unavailable response clear any previous branch for that attachment.

The bridge reads a regular `.git/HEAD` and, when needed, its loose local branch reference. It runs no Git executable or hook. The initial version accepts bounded ASCII branch names. Linked worktrees, packed-only references, unborn branches and alternate ref storage are unavailable. The reply gives no information about modified files, the index or the existence of the referenced object.

## Inspect changes and stage a file

An existing branch grant only ever reads HEAD. On a dedicated bridge for
a trusted, single-owner checkout, opt into additional requests by setting
`JCODE_HARNESS_GIT_MODE` alongside the Git session and root.

| Mode | Additional capabilities | Actions |
| --- | --- | --- |
| Unset | None | None |
| `view` | `session_git_view_v1` | Status and diff |
| `index` | View plus `session_git_index_v1` when allowed | Also stage or unstage a single path |

Invoke Rust `client.session_git(session_id, action)` or TypeScript
`client.sessionGit(sessionId, action)`. Query status first. A diff uses a
literal path, a `staged` flag and the full `expected_head`. An empty diff
path selects visible tracked changes on that side. Index actions require
a nonempty path, the exact two-character `status` for that file and the
same HEAD. Recheck with status on an uncertain outcome. Never repeat an
index action automatically. These requests cannot commit, publish or
change branches.

The bridge runs only fixed operations through `/usr/bin/git` in the
pinned directory. A private temporary Git directory isolates repository
configuration, external helpers and hooks. It respects the owner's XDG
ignore and attribute files, global file settings and their unconditional
includes, plus the checkout's info/exclude and info/attributes. Relative
paths resolve from the project root. Use Git to stage filtered content or
content in repositories with local attribute overrides, worktree config
or config includes. Deletions need no conversion. Index writes still update the
real checkout and can add Git objects. An unrelated writer can race an
operation after the HEAD and status checks. The owner should use this only
with cooperating writers. Inspection peers receive no workspace grants.

Use a conventional Git checkout with an existing index and loose HEAD
reference or detached commit. Read-only sessions cannot change the index.
Workspace and Jcode directories must be disjoint. The filter omits
private paths, ignores submodules and does not detect renames. An empty
list means no visible changes. Files and index must be owned, regular and
bounded. Status reports a count of omitted entries such as symlinks,
conflicts and large files without exposing their paths. The count excludes
private names. A linked index, complex object store or oversized output
can make the operation unavailable. At most 4,096 entries or 1 MiB of
output are accepted. Queries time out after five seconds of Git execution.
The client should retain its separate recorded turn diff when live Git
is unavailable.

## Edit an existing file

Use Rust `client.replace_session_file(session_id, relative_path, expected_sha256, content)` or TypeScript `client.replaceSessionFile(sessionId, relativePath, expectedSha256, content)`. Compute the lowercase hexadecimal SHA-256 of the exact UTF-8 bytes originally read, including line endings.

1. Probe with Rust `None` or omitted TypeScript content. An `ok` reply means this revision is eligible for editing. The probe never writes.
2. Obtain the user's consent for this file on this attachment. Keep draft edits local until the user saves.
3. Pass `Some(text)` in Rust or the new string in TypeScript. An empty string deliberately empties the file. The bridge rechecks access and the previous bytes, writes a temporary file beside the source, syncs it and renames it over the same name. Update the client's base revision only after `ok`.
4. On failure retain the draft. If the reply was lost, the replacement may have succeeded. Read the remote file again and reconcile changes before another explicit save. Never retry automatically or fall back to a local path.

Only existing, owned, writable, single-link UTF-8 files up to 1 MiB are eligible. Hidden components, links, special mode bits and NULs are excluded. Linux and macOS refuse files with extended attributes. Mode and owner are checked. Platform-specific ACLs are not copied. File locking is advisory. An unrelated writer that ignores locks may still race the final path checks and rename. Power-loss durability of the directory entry is not guaranteed.

## OpenRig identity on a dedicated local Core

Set `JCODE_OPENRIG_PORT` to the local Core's numeric port before starting the runtime. The identity check remains fixed to `http://127.0.0.1:<port>/healthz`, without proxying or redirects. Invalid values disable the lookup. The default port is 7433. An isolated runtime started with `JCODE_TEST_SESSION=1` skips discovery unless a port is supplied.

## Local project servers

The CLI socket bridge advertises `project_mcp_v1` only after checking the local daemon identity. A client can call Rust `project_mcp` or TypeScript `projectMcp` with the confirmed session ID and an action. SSH, Iroh, restricted workers, the standalone bridge and stdio do not offer this control.

Listing returns cached tool descriptions and one revision per server. It neither starts a server nor imports settings. Use a listed name and its current revision for the remaining actions.

* Change startup to enable or disable the server in future sessions for this project.
* Refresh to contact a configured server and discover its tools and skills.
* Preview a listed skill or look up an exact skill URI. The bridge verifies the selected file against the manifest. Review its content before adding it to a prompt.

The bridge obtains the folder and launch settings locally. Reopen the list after changing projects, reconnecting or losing a response. A revision from an earlier connection cannot authorize a new action.
