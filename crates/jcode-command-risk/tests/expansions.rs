//! Adversarial tests for words the gate resolves without running anything:
//! function arguments, `set --`, `$$`, timestamps, parameter operators,
//! `$(...)` bodies, inline `bash -c` scripts and the branches of `&&` lists.
//! Each loosening has a bypass next to it that must stay refused.

mod common;

use common::Fixture;

#[test]
fn function_arguments_bind_to_the_literal_call_sites() {
    let fixture = Fixture::new();
    fixture.check(
        true,
        &[
            // A body nobody calls never runs.
        ],
    );
    fixture.check(
        false,
        &[
            "f() { rm -rf \"$1\"; }; f <REPO>",
            "f() { rm -rf \"$1/src\"; }; f \"$UNKNOWN\"",
            "f() { rm -rf \"$1\"; }; f ~/proj",
            "f() { rm -rf \"$2\"; }; f /tmp/fn-x",
            "export HOME=/tmp/x; f() ( : ); { HOME=<HOME>; }; rm -rf ~/proj",
            "f() { PATH=/x; }; f; d=$(mktemp -d) || exit 1; rm -rf \"$d/x\" \"$HOME/proj\"",
            "f() { cd <HOME>; }; f; rm -rf proj",
            "f() { IFS=/; }; E='/tmp/x'; f; rm -rf $E/x",
            "bash -c 'rm -rf ~/proj'",
        ],
    );
}

#[test]
fn positional_parameters_follow_set_and_shift() {
    let fixture = Fixture::new();
    fixture.check(
        true,
        &["set -- /tmp/pos-x one; shift; echo x > \"/tmp/pos-x/$1.log\""],
    );
    fixture.check(
        false,
        &[
            "set -- <REPO>; rm -rf \"$1/src\"",
            "set -- /tmp/pos-x; set foo; rm -rf \"$1\"",
            "set -- $UNKNOWN; rm -rf \"$1/src\"",
            "set -- /tmp/pos-x <REPO>; shift; rm -rf \"$1/src\"",
        ],
    );
}

#[test]
fn process_ids_timestamps_and_trims_stay_in_their_directory() {
    let fixture = Fixture::new();
    fixture.check(
        true,
        &[
            "curl -o /tmp/o.$$ https://example.test; rm -f /tmp/o.$$",
            "cmd > \"<REPO>/src/log-$(date -u +%Y%m%dT%H%M%SZ).txt\"",
            "mv data \".build/data-before-$(date +%s)\"",
            "entry='a|b'; id=${entry%%|*}; cmd > \"/tmp/trim-x/$id.log\"",
        ],
    );
    fixture.check(
        false,
        &[
            "rm -rf \"<REPO>/$(date +%s)\"",
            "mv a \"/tmp/x-$(date +%D)\"",
            "E=$(cat f); n=${E##*/}; rm -rf \"<HOME>/$n\"",
            "E=$(cat f); n=${E%%_*}; rm -rf \"<HOME>/$n\"",
            "rm -rf \"$(basename <REPO>)\"",
        ],
    );
}

#[test]
#[cfg(unix)]
fn runtime_path_components_are_not_checked_through_stand_ins() {
    let fixture = Fixture::new();
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let root = temp.path().display();
    fixture.check(true, &[&format!("rm -f \"{root}/file-$$\"")]);
    std::os::unix::fs::symlink(fixture.home(), temp.path().join("1700000000")).unwrap();
    fixture.check(
        false,
        &[
            &format!("rm -rf \"{root}/$(date +%s)/.ssh\""),
            &format!("rm -rf \"{root}/$$/.ssh\""),
            &format!("stamp=$(date +%s); rm -rf \"{root}/$stamp/.ssh\""),
            &format!("find \"{root}/$(date +%s)/.ssh\" -delete"),
            &format!("mv file \"{root}/$(date +%s)/.ssh\""),
            &format!("rm -rf \"{root}/$(date +%s)\""),
            &format!("cmd > \"{root}/log-$(date +%s)\""),
        ],
    );
}

#[test]
fn substitutions_see_the_variables_around_them() {
    let fixture = Fixture::new();
    fixture.check(
        true,
        &[
            "X=/tmp/sub-x; echo \"$(rm -rf $X/y)\"",
            "echo \"$(X=/tmp/sub-x; rm -rf $X/y)\"",
        ],
    );
    fixture.check(
        false,
        &[
            "X=<REPO>; echo \"$(rm -rf $X/src)\"",
            "X=/tmp/sub-x; echo \"$(rm -rf $X/y)\"; X=<REPO>; echo \"$(rm -rf $X/y)\"",
            "cat <<EOF\n$(rm -rf ~/proj)\nEOF",
            "echo `rm -rf ~/proj`",
            "echo \"it's $(rm -rf ~/proj)\"",
        ],
    );
}

#[test]
fn a_variable_set_on_one_branch_is_named_in_the_refusal() {
    let fixture = Fixture::new();
    let (_, explanation) = fixture.verdict("cd /tmp/br-x && E=/tmp/br-x/out; cmd > \"$E/log\"");
    assert!(explanation.contains("assigned only when"), "{explanation}");
    fixture.check(
        false,
        &[
            "cd /tmp/br-x && E=/tmp/br-x/out; cmd > \"$E/log\"",
            "true || E=/tmp/br-x; rm -rf \"$E/src\"",
        ],
    );
    fixture.check(
        true,
        &[
            "cd /tmp/br-x || exit 1; E=$PWD; cmd > \"$E/log\"",
            "cd /tmp/br-x; R=$PWD; cmd > \"$R/log\"",
        ],
    );
}

#[test]
fn generated_scripts_stay_refused_and_cloned_ones_do_not() {
    let fixture = Fixture::new();
    fixture.check(
        false,
        &[
            "echo 'rm -rf ~' >> /tmp/gen-x/s.sh; bash /tmp/gen-x/s.sh",
            "cat > /tmp/gen-x/a.mjs <<'EOF'\nconsole.log(1)\nEOF\nnode /tmp/gen-x/a.mjs",
            "exec rm -rf ~/proj",
            "cd /tmp/gen-x; cat >> s.ts <<'EOF'\nconsole.log(1)\nEOF\n(env -i PATH=\"$PATH\" bun s.ts > out.log)",
            "echo x > /tmp/gen-x/a.py; timeout 5 python3 /tmp/gen-x/a.py",
        ],
    );
    fixture.check(
        true,
        &[
            "git clone https://example.test/r /tmp/clone-x && bash /tmp/clone-x/run.sh",
            "git clone --no-local \"$PWD\" /tmp/clone-x && env -u TOKEN bash /tmp/clone-x/rerun.sh",
            "git clone https://example.test/r /tmp/clone-x && bash <HOME>/notes/probe.sh /tmp/clone-x",
            "exec > >(tee /tmp/exec-x/log) 2>&1; echo hi",
        ],
    );
}

#[test]
fn a_shared_temporary_root_is_never_disposable_itself() {
    Fixture::new().check(
        false,
        &["rm -rf /tmp", "rm -rf /tmp/", "D=/tmp; rm -rf \"$D\""],
    );
}

#[test]
fn grouping_words_do_not_hide_the_program() {
    Fixture::new().check(
        false,
        &[
            "{ rm -rf ~/proj; }",
            "! rm -rf ~/proj",
            "f() { rm -rf <REPO>; }; f",
        ],
    );
}
