//! Copy and move of files and folders: within a folder tree, between buckets,
//! and between servers.
//!
//! Where the server can do it, nothing passes through this computer: a move
//! within one connection is a rename, and an S3 copy within one account is a
//! server-side copy. Everything else is downloaded to a temporary file and
//! uploaded again, one file at a time.

use anyhow::{Result, bail};

use crate::remote::Remote;
use crate::s3::{self, Entry, Progress};

/// Files and folders put on the clipboard with Copy or Cut.
#[derive(Clone)]
pub struct Clip {
    /// Tab they were copied from. Server-side operations need both ends in
    /// the same tab, since only then is it the same connection.
    pub tab_id: u64,
    pub client: Remote,
    pub bucket: String,
    pub items: Vec<Entry>,
    /// Cut: the originals are removed once the copy is complete.
    pub cut: bool,
}

/// Where a paste goes.
pub struct Target {
    pub tab_id: u64,
    pub client: Remote,
    pub bucket: String,
    /// Folder to paste into, ending in `/` (or empty for the top).
    pub prefix: String,
}

/// How a paste is carried out.
pub enum Plan {
    /// Moves within one connection and bucket: (from, to) per item.
    Rename(Vec<(String, String)>),
    /// Copies every file, then removes the originals when `cut`.
    Copy {
        /// (source key, destination key, size). Keys ending in `/` are
        /// folders.
        files: Vec<(String, String, u64)>,
        /// The server copies; nothing is downloaded.
        server_side: bool,
        cut: bool,
    },
}

impl Plan {
    /// Bytes reported through the progress callback over the whole run.
    pub fn total(&self) -> u64 {
        match self {
            Plan::Rename(_) => 0,
            Plan::Copy {
                files, server_side, ..
            } => {
                let bytes: u64 = files.iter().map(|f| f.2).sum();
                // Down and up again.
                if *server_side { bytes } else { bytes * 2 }
            }
        }
    }

    /// Number of items (rename) or files (copy) handled.
    pub fn count(&self) -> usize {
        match self {
            Plan::Rename(moves) => moves.len(),
            Plan::Copy { files, .. } => files.iter().filter(|f| !f.0.ends_with('/')).count(),
        }
    }
}

/// The key `src` gets when the top-level `item` it belongs to is pasted into
/// `prefix`: the item keeps its name, and everything inside keeps its place.
pub fn dest_key(item: &Entry, src: &str, prefix: &str) -> String {
    let top = format!(
        "{prefix}{}{}",
        item.name,
        if item.is_dir { "/" } else { "" }
    );
    match src.strip_prefix(&item.key) {
        Some(rest) if item.is_dir => format!("{top}{rest}"),
        _ => top,
    }
}

/// Refuses pastes that make no sense: an item onto itself, or a folder into
/// its own subfolder. Compared by address, so it also holds between two tabs
/// of the same server, where a move into itself would copy the folder into
/// itself and then delete both.
// ponytail: one server reached under two spellings (`host` and `me@host`, or
// FTP and FTPS) is not recognised. Compare resolved endpoints if that bites.
pub fn check_same_place(clip: &Clip, target: &Target) -> Result<()> {
    let into = target.client.uri(&target.bucket, &target.prefix);
    for item in &clip.items {
        let from = clip.client.uri(&clip.bucket, &item.key);
        let to = dest_key(item, &item.key, &target.prefix);
        if target.client.uri(&target.bucket, &to) == from {
            bail!("{} is already in this folder", item.name);
        }
        if item.is_dir && into.starts_with(&from) {
            bail!("cannot put the folder {} inside itself", item.name);
        }
    }
    Ok(())
}

/// Checks the paste and lists what it does. Refuses to replace anything
/// that exists at the destination.
pub async fn plan(clip: &Clip, target: &Target) -> Result<Plan> {
    let same_tab = clip.tab_id == target.tab_id;
    check_same_place(clip, target)?;
    for item in &clip.items {
        let to = dest_key(item, &item.key, &target.prefix);
        if target.client.taken(&target.bucket, &to).await? {
            bail!("{} already exists", target.client.path(&to));
        }
    }
    let is_s3 = matches!(clip.client, Remote::S3(_));
    if clip.cut && same_tab && (!is_s3 || clip.bucket == target.bucket) {
        return Ok(Plan::Rename(
            clip.items
                .iter()
                .map(|i| (i.key.clone(), dest_key(i, &i.key, &target.prefix)))
                .collect(),
        ));
    }
    let mut files = Vec::new();
    for item in &clip.items {
        let found = if item.is_dir {
            clip.client.list_all(&clip.bucket, &item.key).await?
        } else {
            vec![(item.key.clone(), item.size, item.modified)]
        };
        for (key, size, _) in found {
            let to = dest_key(item, &key, &target.prefix);
            files.push((key, to, size));
        }
    }
    // Folders before what they hold, so empty ones are made in order.
    files.sort_by_key(|f| (!f.0.ends_with('/'), f.0.matches('/').count()));
    Ok(Plan::Copy {
        files,
        server_side: same_tab && is_s3,
        cut: clip.cut,
    })
}

/// Carries out a plan. Stops at the first error: the files copied so far
/// stay, and the originals of a move are kept.
pub async fn run(plan: &Plan, clip: &Clip, target: &Target, progress: Progress<'_>) -> Result<()> {
    match plan {
        Plan::Rename(moves) => {
            for (from, to) in moves {
                target.client.rename(&target.bucket, from, to).await?;
            }
            return Ok(());
        }
        Plan::Copy {
            files,
            server_side: true,
            ..
        } => {
            let Remote::S3(c) = &target.client else {
                bail!("server-side copy needs S3");
            };
            for (from, to, size) in files {
                s3::copy_object(c, &clip.bucket, from, &target.bucket, to).await?;
                progress(*size);
            }
        }
        Plan::Copy { files, .. } => {
            for (from, to, _) in files {
                if to.ends_with('/') {
                    // Folders also appear as the files in them are uploaded;
                    // this keeps empty ones. One that exists already is fine.
                    let _ = target.client.create_folder(&target.bucket, to).await;
                    continue;
                }
                let tmp = tempfile::NamedTempFile::new()?;
                clip.client
                    .download_file(&clip.bucket, from, tmp.path(), progress)
                    .await?;
                target
                    .client
                    .upload_file(&target.bucket, to, tmp.path(), progress)
                    .await?;
            }
        }
    }
    if let Plan::Copy { cut: true, .. } = plan {
        // Everything arrived; only now are the originals removed.
        clip.client
            .delete_entries(&clip.bucket, &clip.items)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(key: &str) -> Entry {
        let is_dir = key.ends_with('/');
        let name = key.trim_end_matches('/').rsplit('/').next().unwrap();
        Entry {
            name: name.to_string(),
            key: key.to_string(),
            is_dir,
            size: 0,
            modified: None,
        }
    }

    fn target(bucket: &str, prefix: &str) -> Target {
        Target {
            tab_id: 1,
            client: Remote::S3(s3::build_client(&Default::default())),
            bucket: bucket.into(),
            prefix: prefix.into(),
        }
    }

    #[test]
    fn destination_keys() {
        let file = entry("a/b/c.txt");
        assert_eq!(dest_key(&file, "a/b/c.txt", "x/"), "x/c.txt");
        assert_eq!(dest_key(&file, "a/b/c.txt", ""), "c.txt");
        let dir = entry("a/b/");
        assert_eq!(dest_key(&dir, "a/b/", "x/"), "x/b/");
        assert_eq!(dest_key(&dir, "a/b/d/e.txt", "x/"), "x/b/d/e.txt");
    }

    #[tokio::test]
    async fn pasting_into_itself_is_refused() {
        let dir = entry("a/b/");
        let file = entry("a/c.txt");
        let clip = |bucket: &str, items: &[Entry]| Clip {
            // Another tab: the check does not depend on it.
            tab_id: 7,
            client: target(bucket, "").client,
            bucket: bucket.into(),
            items: items.to_vec(),
            cut: true,
        };
        let err = |c: Clip, t: &Target| check_same_place(&c, t).unwrap_err().to_string();
        let f = std::slice::from_ref(&file);
        let d = std::slice::from_ref(&dir);
        assert!(err(clip("bkt", f), &target("bkt", "a/")).contains("already in this folder"));
        assert!(err(clip("bkt", d), &target("bkt", "a/b/")).contains("inside itself"));
        assert!(err(clip("bkt", d), &target("bkt", "a/b/z/")).contains("inside itself"));
        // A sibling folder that starts with the same letters is fine.
        assert!(check_same_place(&clip("bkt", d), &target("bkt", "a/bc/")).is_ok());
        assert!(check_same_place(&clip("other", &[dir, file]), &target("bkt", "a/")).is_ok());
    }

    #[test]
    fn plan_totals() {
        let files = vec![
            ("a/".into(), "x/a/".into(), 0),
            ("a/1".into(), "x/a/1".into(), 10),
            ("a/2".into(), "x/a/2".into(), 5),
        ];
        let local = Plan::Copy {
            files: files.clone(),
            server_side: false,
            cut: false,
        };
        assert_eq!((local.total(), local.count()), (30, 2));
        let server = Plan::Copy {
            files,
            server_side: true,
            cut: true,
        };
        assert_eq!(server.total(), 15);
        assert_eq!(Plan::Rename(vec![("a".into(), "b".into())]).count(), 1);
    }
}

/// Copy and move against a real SFTP server, within one connection and
/// between two:
/// `SFTP_TEST_HOST=user@host:port [SFTP_TEST_KEY=…] [SFTP_TEST_DIR=…]
/// cargo test clip_round_trip -- --ignored`
#[cfg(test)]
#[tokio::test]
#[ignore = "needs an SSH server"]
async fn clip_round_trip() {
    use std::sync::Arc;

    use crate::config::{Protocol, ServerProfile};
    use crate::sftp;

    let env = |k| std::env::var(k).unwrap_or_default();
    let profile = ServerProfile {
        protocol: Protocol::Sftp,
        host: env("SFTP_TEST_HOST"),
        key_file: env("SFTP_TEST_KEY"),
        password: env("SFTP_TEST_PASSWORD"),
        bucket: env("SFTP_TEST_DIR"),
        ..Default::default()
    };
    let one = Remote::Sftp(Arc::new(sftp::Conn::new(&profile)));
    let other = Remote::Sftp(Arc::new(sftp::Conn::new(&profile)));
    let base = format!("{}fstasher-clip/", one.start_prefix().await.unwrap());
    let local = tempfile::tempdir().unwrap();
    let src = local.path().join("f.bin");
    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&src, &data).unwrap();
    one.upload_file("", &format!("{base}a/f.bin"), &src, &|_| {})
        .await
        .unwrap();
    one.upload_file("", &format!("{base}a/sub/g.bin"), &src, &|_| {})
        .await
        .unwrap();
    one.create_folder("", &format!("{base}a/empty/"))
        .await
        .unwrap();
    one.create_folder("", &format!("{base}dst/")).await.unwrap();

    let folder = Entry {
        name: "a".into(),
        key: format!("{base}a/"),
        is_dir: true,
        size: 0,
        modified: None,
    };
    let clip_of = |client: &Remote, tab_id, cut| Clip {
        tab_id,
        client: client.clone(),
        bucket: String::new(),
        items: vec![folder.clone()],
        cut,
    };
    let target = |client: &Remote, tab_id, prefix: &str| Target {
        tab_id,
        client: client.clone(),
        bucket: String::new(),
        prefix: prefix.into(),
    };
    let paste = async |clip: &Clip, target: &Target| -> Result<Plan> {
        let plan = plan(clip, target).await?;
        run(&plan, clip, target, &|_| {}).await?;
        Ok(plan)
    };

    // Into itself: refused.
    let clip = clip_of(&one, 1, false);
    let err = plan(&clip, &target(&one, 1, &format!("{base}a/sub/")))
        .await
        .err()
        .unwrap();
    assert!(err.to_string().contains("inside itself"), "{err}");
    // Also from another connection to the same server.
    let err = plan(
        &clip_of(&one, 1, true),
        &target(&other, 2, &format!("{base}a/sub/")),
    )
    .await
    .err()
    .unwrap();
    assert!(err.to_string().contains("inside itself"), "{err}");

    // Copy within one connection: downloaded and uploaded again, empty
    // folders included.
    let plan1 = paste(&clip, &target(&one, 1, &format!("{base}dst/")))
        .await
        .unwrap();
    assert!(matches!(
        plan1,
        Plan::Copy {
            server_side: false,
            ..
        }
    ));
    assert_eq!(plan1.count(), 2);
    assert_eq!(
        one.get_bytes("", &format!("{base}dst/a/sub/g.bin"))
            .await
            .unwrap(),
        data
    );
    assert!(
        one.object_exists("", &format!("{base}dst/a/empty/"))
            .await
            .unwrap()
    );
    assert!(
        one.object_exists("", &format!("{base}a/f.bin"))
            .await
            .unwrap()
    );

    // Again: the destination exists now.
    let err = plan(&clip, &target(&one, 1, &format!("{base}dst/")))
        .await
        .err()
        .unwrap();
    assert!(err.to_string().contains("already exists"), "{err}");

    // Move between two connections: copied, then the original removed.
    let moved = paste(
        &clip_of(&one, 1, true),
        &target(&other, 2, &format!("{base}dst/a/sub/")),
    )
    .await
    .unwrap();
    assert!(matches!(moved, Plan::Copy { cut: true, .. }));
    assert!(!one.object_exists("", &format!("{base}a/")).await.unwrap());
    assert_eq!(
        other
            .get_bytes("", &format!("{base}dst/a/sub/a/f.bin"))
            .await
            .unwrap(),
        data
    );

    // Move within one connection: a rename.
    let mut back = clip_of(&one, 1, true);
    back.items[0].key = format!("{base}dst/a/");
    let renamed = paste(&back, &target(&one, 1, &base)).await.unwrap();
    assert!(matches!(renamed, Plan::Rename(_)));
    assert!(
        one.object_exists("", &format!("{base}a/sub/a/f.bin"))
            .await
            .unwrap()
    );
    assert!(
        !one.object_exists("", &format!("{base}dst/a/"))
            .await
            .unwrap()
    );

    let all: Vec<String> = one
        .list_all("", &base)
        .await
        .unwrap()
        .into_iter()
        .map(|(k, ..)| k)
        .collect();
    one.delete_keys("", &all).await.unwrap();
}
