use super::*;

#[tokio::test]
async fn stage_failure_before_rename_keeps_original_and_removes_temporary_files() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first");
    let blocked = dir.path().join("blocked");
    fs::write(&first, b"original bytes\n").unwrap();
    let (original, _) = observe(first.clone()).await.unwrap();
    let (missing, _) = observe(blocked.join("second")).await.unwrap();
    fs::write(&blocked, b"external bytes\n").unwrap();

    let locks = lock_all([first.clone(), blocked.join("second")]).await;
    assert!(
        commit_all(
            locks,
            vec![
                original.replace(b"replacement".to_vec()),
                missing.replace(b"second".to_vec())
            ]
        )
        .await
        .is_err()
    );
    assert_eq!(fs::read(first).unwrap(), b"original bytes\n");
    assert_eq!(fs::read(blocked).unwrap(), b"external bytes\n");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[tokio::test]
async fn batch_conflict_on_second_file_does_not_change_any_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut changes = Vec::new();
    for name in ["first", "second", "third"] {
        let path = dir.path().join(name);
        fs::write(&path, name).unwrap();
        let (snapshot, _) = observe(path).await.unwrap();
        changes.push(snapshot.replace(b"replacement".to_vec()));
    }
    let second = dir.path().join("second");
    // Exercise the hash, not just a timestamp or length comparison.
    let mtime = fs::metadata(&second).unwrap().modified().unwrap();
    fs::write(&second, "extern").unwrap();
    File::options()
        .write(true)
        .open(&second)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    assert_eq!(fs::metadata(&second).unwrap().modified().unwrap(), mtime);

    let locks = lock_all(["first", "second", "third"].map(|name| dir.path().join(name))).await;
    let error = commit_all(locks, changes).await.unwrap_err();
    assert!(error.downcast_ref::<WriteConflict>().is_some(), "{error}");
    assert_eq!(
        fs::read_to_string(dir.path().join("first")).unwrap(),
        "first"
    );
    assert_eq!(fs::read_to_string(second).unwrap(), "extern");
    assert_eq!(
        fs::read_to_string(dir.path().join("third")).unwrap(),
        "third"
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
}

#[tokio::test]
async fn create_makes_parents_but_refuses_an_externally_created_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/new");
    let (snapshot, original) = observe(path.clone()).await.unwrap();
    assert!(original.is_none());
    commit(lock(&path).await, snapshot, b"new file".to_vec())
        .await
        .unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"new file");

    let late = dir.path().join("late");
    let (snapshot, _) = observe(late.clone()).await.unwrap();
    fs::write(&late, b"external file").unwrap();
    let error = commit(lock(&late).await, snapshot, b"tool file".to_vec())
        .await
        .unwrap_err();
    assert!(error.downcast_ref::<WriteConflict>().is_some(), "{error}");
    assert_eq!(fs::read(late).unwrap(), b"external file");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[cfg(unix)]
#[tokio::test]
async fn replacement_preserves_symlink_mode_and_open_readers() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = tempfile::tempdir().unwrap();
    let referent = dir.path().join("original");
    let link = dir.path().join("link");
    fs::write(&referent, b"old file with a long tail").unwrap();
    fs::set_permissions(&referent, Permissions::from_mode(0o751)).unwrap();
    symlink("original", &link).unwrap();
    let mut reader = File::open(&link).unwrap();
    let (snapshot, _) = observe(link.clone()).await.unwrap();
    commit(lock(&link).await, snapshot, b"new".to_vec())
        .await
        .unwrap();

    assert_eq!(fs::read_link(&link).unwrap(), Path::new("original"));
    assert_eq!(fs::read(&link).unwrap(), b"new");
    assert_eq!(
        fs::metadata(&referent).unwrap().permissions().mode() & 0o7777,
        0o751
    );
    let mut old = String::new();
    reader.read_to_string(&mut old).unwrap();
    assert_eq!(old, "old file with a long tail");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_retarget_after_observation_is_a_conflict() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a"), b"original a").unwrap();
    fs::write(dir.path().join("b"), b"original b").unwrap();
    let link = dir.path().join("link");
    symlink("a", &link).unwrap();
    let (snapshot, _) = observe(link.clone()).await.unwrap();
    fs::remove_file(&link).unwrap();
    symlink("b", &link).unwrap();

    let error = commit(lock(&link).await, snapshot, b"tool file".to_vec())
        .await
        .unwrap_err();
    assert!(error.downcast_ref::<WriteConflict>().is_some(), "{error}");
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("b"));
    assert_eq!(fs::read(dir.path().join("a")).unwrap(), b"original a");
    assert_eq!(fs::read(&link).unwrap(), b"original b");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
}

#[tokio::test]
async fn concurrent_tool_commits_serialized_by_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file.txt");
    fs::write(&path, "").unwrap();
    let tasks: Vec<_> = (0..32)
        .map(|index| {
            let path = path.clone();
            tokio::spawn(async move {
                let lock = lock(&path).await;
                let (snapshot, bytes) = observe(path).await.unwrap();
                let mut content = bytes.unwrap();
                tokio::task::yield_now().await;
                content.extend_from_slice(format!("{index}\n").as_bytes());
                commit(lock, snapshot, content).await.unwrap();
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 32);
}

#[cfg(unix)]
#[tokio::test]
async fn removing_a_link_to_a_directory_keeps_the_directory() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    let link = dir.path().join("link");
    fs::create_dir(&real).unwrap();
    fs::write(real.join("kept"), b"kept").unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let (snapshot, bytes) = observe(link.clone()).await.unwrap();
    assert!(bytes.is_none());
    assert!(snapshot.entry_exists());
    let locks = lock(&link).await;
    commit_all(locks, vec![snapshot.remove()]).await.unwrap();

    assert!(fs::symlink_metadata(&link).is_err());
    assert_eq!(fs::read(real.join("kept")).unwrap(), b"kept");
}

#[cfg(unix)]
#[tokio::test]
async fn writing_through_a_link_to_a_directory_fails_and_keeps_the_link() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    let link = dir.path().join("link");
    fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let (snapshot, _) = observe(link.clone()).await.unwrap();
    let locks = lock(&link).await;
    assert!(
        commit_all(locks, vec![snapshot.replace(b"bytes".to_vec())])
            .await
            .is_err()
    );
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    assert!(real.is_dir());
}
