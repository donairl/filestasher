//! Thin wrapper over aws-sdk-s3.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use aws_sdk_s3::Client;
use aws_sdk_s3::config::timeout::TimeoutConfig;
use aws_sdk_s3::config::{
    BehaviorVersion, Credentials, Region, RequestChecksumCalculation, ResponseChecksumValidation,
};
use aws_sdk_s3::error::{DisplayErrorContext, ProvideErrorMetadata, SdkError};
use aws_sdk_s3::presigning::PresigningConfig;
use aws_sdk_s3::primitives::{ByteStream, Length};
use aws_sdk_s3::types::{
    BucketLocationConstraint, CompletedMultipartUpload, CompletedPart, CreateBucketConfiguration,
    Delete, ObjectIdentifier,
};
use tokio::io::AsyncWriteExt;

use crate::config::ServerProfile;

const MULTIPART_THRESHOLD: u64 = 32 * 1024 * 1024;
const MIN_PART_SIZE: u64 = 16 * 1024 * 1024;
const MAX_PARTS: u64 = 10_000;
/// Parts of one multipart upload sent at once. Each streams from the file,
/// so this does not multiply memory use.
const PARALLEL_PARTS: usize = 4;
/// Entries fetched per listing request.
const PAGE_SIZE: i32 = 1000;

/// A file found by a recursive listing: (key, size, modified). Folders, on
/// the servers that have them, come with size 0 and no time.
pub type Listed = (String, u64, Option<i64>);

/// Size and modification time (Unix seconds) of one file.
pub type Stat = (u64, Option<i64>);

/// Called with the number of bytes just transferred.
pub type Progress<'a> = &'a (dyn Fn(u64) + Send + Sync);

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    /// Full key for objects, full prefix (ending in `/`) for folders, bucket
    /// name for buckets.
    pub key: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<i64>,
}

fn sdk_err<E, R>(what: &str, e: SdkError<E, R>) -> anyhow::Error
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
    R: std::fmt::Debug,
{
    match (e.code(), e.message()) {
        (Some(code), Some(msg)) => anyhow!("{what}: {code}: {msg}"),
        (Some(code), None) => anyhow!("{what}: {code}"),
        _ => anyhow!("{what}: {}", DisplayErrorContext(&e)),
    }
}

pub fn build_client(p: &ServerProfile) -> Client {
    let region = match p.region.trim() {
        "" => "us-east-1",
        r => r,
    };
    let mut builder = aws_sdk_s3::Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new(region.to_string()))
        .credentials_provider(Credentials::new(
            p.access_key.trim(),
            p.secret_key.trim(),
            None,
            None,
            "filestasher",
        ))
        .force_path_style(p.path_style)
        // Many S3-compatible servers reject the newer default checksums.
        .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
        .response_checksum_validation(ResponseChecksumValidation::WhenRequired)
        .timeout_config(
            TimeoutConfig::builder()
                .connect_timeout(Duration::from_secs(10))
                .build(),
        );
    let endpoint = p.endpoint.trim();
    if !endpoint.is_empty() {
        builder = builder.endpoint_url(endpoint);
    }
    Client::from_conf(builder.build())
}

/// Checks that the profile can reach its default bucket, or list buckets when
/// none is set.
pub async fn test_connection(client: &Client, bucket: &str) -> Result<String> {
    if bucket.is_empty() {
        let n = list_buckets(client).await?.len();
        Ok(format!("Connection OK, {n} bucket(s) visible."))
    } else {
        client
            .head_bucket()
            .bucket(bucket)
            .send()
            .await
            .map_err(|e| sdk_err("head bucket", e))?;
        Ok(format!("Connection OK, bucket \"{bucket}\" reachable."))
    }
}

pub async fn list_buckets(client: &Client) -> Result<Vec<Entry>> {
    let resp = client
        .list_buckets()
        .send()
        .await
        .map_err(|e| sdk_err("list buckets", e))?;
    let mut out: Vec<Entry> = resp
        .buckets()
        .iter()
        .filter_map(|b| {
            let name = b.name()?.to_string();
            Some(Entry {
                key: name.clone(),
                name,
                is_dir: true,
                size: 0,
                modified: b.creation_date().map(|d| d.secs()),
            })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// One page of a folder listing.
pub struct Page {
    pub entries: Vec<Entry>,
    /// Token for the next page, `None` on the last one.
    pub next: Option<String>,
}

/// Lists one page of a folder level, at most [`PAGE_SIZE`] entries. Within the
/// page sub-folders come first, then objects. Pass the previous page's `next`
/// as `token` to continue.
pub async fn list_page(
    client: &Client,
    bucket: &str,
    prefix: &str,
    token: Option<String>,
) -> Result<Page> {
    let resp = client
        .list_objects_v2()
        .bucket(bucket)
        .prefix(prefix)
        .delimiter("/")
        .max_keys(PAGE_SIZE)
        .set_continuation_token(token)
        .send()
        .await
        .map_err(|e| sdk_err("list objects", e))?;
    let mut out = Vec::new();
    for cp in resp.common_prefixes() {
        let Some(p) = cp.prefix() else { continue };
        let name = p.strip_prefix(prefix).unwrap_or(p).trim_end_matches('/');
        if name.is_empty() {
            continue;
        }
        out.push(Entry {
            name: name.to_string(),
            key: p.to_string(),
            is_dir: true,
            size: 0,
            modified: None,
        });
    }
    for obj in resp.contents() {
        let Some(key) = obj.key() else { continue };
        // The folder's own marker object.
        if key == prefix {
            continue;
        }
        out.push(Entry {
            name: key.strip_prefix(prefix).unwrap_or(key).to_string(),
            key: key.to_string(),
            is_dir: false,
            size: obj.size().unwrap_or(0).max(0) as u64,
            modified: obj.last_modified().map(|d| d.secs()),
        });
    }
    out.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
    let next = match resp.is_truncated() {
        Some(true) => resp.next_continuation_token().map(str::to_string),
        _ => None,
    };
    Ok(Page { entries: out, next })
}

/// Every object under `prefix`, as (key, size, modified).
pub async fn list_all(client: &Client, bucket: &str, prefix: &str) -> Result<Vec<Listed>> {
    let mut out = Vec::new();
    let mut pages = client
        .list_objects_v2()
        .bucket(bucket)
        .prefix(prefix)
        .into_paginator()
        .send();
    while let Some(page) = pages.next().await {
        let page = page.map_err(|e| sdk_err("list objects", e))?;
        for obj in page.contents() {
            if let Some(key) = obj.key() {
                out.push((
                    key.to_string(),
                    obj.size().unwrap_or(0).max(0) as u64,
                    obj.last_modified().map(|d| d.secs()),
                ));
            }
        }
    }
    Ok(out)
}

/// Whether an object exists at `key`.
pub async fn object_exists(client: &Client, bucket: &str, key: &str) -> Result<bool> {
    match client.head_object().bucket(bucket).key(key).send().await {
        Ok(_) => Ok(true),
        Err(e) if e.as_service_error().is_some_and(|s| s.is_not_found()) => Ok(false),
        Err(e) => Err(sdk_err(&format!("check {key}"), e)),
    }
}

/// Size and modification time of the object at `key`, if there is one.
pub async fn stat(client: &Client, bucket: &str, key: &str) -> Result<Option<Stat>> {
    match client.head_object().bucket(bucket).key(key).send().await {
        Ok(o) => Ok(Some((
            o.content_length().unwrap_or(0).max(0) as u64,
            o.last_modified().map(|d| d.secs()),
        ))),
        Err(e) if e.as_service_error().is_some_and(|s| s.is_not_found()) => Ok(None),
        Err(e) => Err(sdk_err(&format!("check {key}"), e)),
    }
}

/// Reads at most the first `limit` bytes of an object.
pub async fn get_head(client: &Client, bucket: &str, key: &str, limit: u64) -> Result<Vec<u8>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let resp = client
        .get_object()
        .bucket(bucket)
        .key(key)
        .range(format!("bytes=0-{}", limit - 1))
        .send()
        .await
        .map_err(|e| sdk_err(&format!("download {key}"), e))?;
    // A server that ignores the range sends the whole object: stop reading
    // at the limit anyway.
    let mut out = Vec::new();
    let mut body = resp.body;
    while (out.len() as u64) < limit
        && let Some(chunk) = body
            .try_next()
            .await
            .with_context(|| format!("download {key}"))?
    {
        out.extend_from_slice(&chunk);
    }
    out.truncate(limit as usize);
    Ok(out)
}

/// Reads a whole object into memory.
pub async fn get_bytes(client: &Client, bucket: &str, key: &str) -> Result<Vec<u8>> {
    let resp = client
        .get_object()
        .bucket(bucket)
        .key(key)
        .send()
        .await
        .map_err(|e| sdk_err(&format!("download {key}"), e))?;
    let data = resp
        .body
        .collect()
        .await
        .with_context(|| format!("cannot read {key}"))?;
    Ok(data.to_vec())
}

pub async fn download_file(
    client: &Client,
    bucket: &str,
    key: &str,
    dest: &Path,
    progress: Progress<'_>,
) -> Result<()> {
    let resp = client
        .get_object()
        .bucket(bucket)
        .key(key)
        .send()
        .await
        .map_err(|e| sdk_err(&format!("download {key}"), e))?;
    if let Some(dir) = dest.parent() {
        tokio::fs::create_dir_all(dir)
            .await
            .with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let result = async {
        let mut file = tokio::fs::File::create(dest).await?;
        let mut body = resp.body;
        while let Some(chunk) = body.try_next().await.map_err(std::io::Error::other)? {
            file.write_all(&chunk).await?;
            progress(chunk.len() as u64);
        }
        file.flush().await
    }
    .await;
    if let Err(e) = result {
        // Do not leave a truncated file behind.
        let _ = tokio::fs::remove_file(dest).await;
        return Err(e).with_context(|| format!("cannot write {}", dest.display()));
    }
    Ok(())
}

pub async fn upload_file(
    client: &Client,
    bucket: &str,
    key: &str,
    src: &Path,
    progress: Progress<'_>,
) -> Result<()> {
    let size = tokio::fs::metadata(src)
        .await
        .with_context(|| format!("cannot read {}", src.display()))?
        .len();
    if size <= MULTIPART_THRESHOLD {
        let body = ByteStream::from_path(src)
            .await
            .with_context(|| format!("cannot read {}", src.display()))?;
        client
            .put_object()
            .bucket(bucket)
            .key(key)
            .content_type(content_type(key))
            .body(body)
            .send()
            .await
            .map_err(|e| sdk_err(&format!("upload {key}"), e))?;
        progress(size);
        return Ok(());
    }

    let upload_id = client
        .create_multipart_upload()
        .bucket(bucket)
        .key(key)
        .content_type(content_type(key))
        .send()
        .await
        .map_err(|e| sdk_err(&format!("upload {key}"), e))?
        .upload_id()
        .context("server returned no upload id")?
        .to_string();

    // Frees the parts stored so far unless the upload completes, whether it
    // fails or is cancelled by dropping this future.
    let mut guard = AbortOnDrop {
        client: client.clone(),
        bucket: bucket.to_string(),
        key: key.to_string(),
        upload_id: Some(upload_id.clone()),
    };
    let parts = upload_parts(client, bucket, key, src, size, &upload_id, progress).await?;
    client
        .complete_multipart_upload()
        .bucket(bucket)
        .key(key)
        .upload_id(&upload_id)
        .multipart_upload(
            CompletedMultipartUpload::builder()
                .set_parts(Some(parts))
                .build(),
        )
        .send()
        .await
        .map_err(|e| sdk_err(&format!("upload {key}"), e))?;
    guard.upload_id = None;
    Ok(())
}

/// MIME type for `key`, guessed from its extension, so browsers and static
/// sites serve the object correctly instead of as a download.
fn content_type(key: &str) -> String {
    mime_guess::from_path(key)
        .first_or_octet_stream()
        .essence_str()
        .to_string()
}

/// Aborts a multipart upload when dropped while `upload_id` is still set.
struct AbortOnDrop {
    client: Client,
    bucket: String,
    key: String,
    upload_id: Option<String>,
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        let Some(upload_id) = self.upload_id.take() else {
            return;
        };
        // Drop cannot await: abort in the background, best effort.
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let request = self
            .client
            .abort_multipart_upload()
            .bucket(&self.bucket)
            .key(&self.key)
            .upload_id(upload_id);
        rt.spawn(async move {
            let _ = request.send().await;
        });
    }
}

async fn upload_parts(
    client: &Client,
    bucket: &str,
    key: &str,
    src: &Path,
    size: u64,
    upload_id: &str,
    progress: Progress<'_>,
) -> Result<Vec<CompletedPart>> {
    use futures_util::StreamExt;
    use futures_util::stream::FuturesUnordered;

    let part_size = MIN_PART_SIZE.max(size.div_ceil(MAX_PARTS));
    // (part number, offset, length)
    let mut parts = (0..size.div_ceil(part_size)).map(|i| {
        let offset = i * part_size;
        (i as i32 + 1, offset, part_size.min(size - offset))
    });
    let mut running = FuturesUnordered::new();
    let mut done = Vec::new();
    loop {
        // Topped up as parts finish, so at most `PARALLEL_PARTS` are in flight.
        while running.len() < PARALLEL_PARTS
            && let Some((number, offset, len)) = parts.next()
        {
            running.push(upload_part(
                client, bucket, key, src, upload_id, number, offset, len, progress,
            ));
        }
        match running.next().await {
            // The first error returns, dropping the parts in flight.
            Some(part) => done.push(part?),
            None => break,
        }
    }
    // Completing the upload needs the parts in ascending order.
    done.sort_by_key(|p| p.part_number());
    Ok(done)
}

/// Sends `len` bytes of `src` from `offset` as part `number`.
#[allow(clippy::too_many_arguments)]
async fn upload_part(
    client: &Client,
    bucket: &str,
    key: &str,
    src: &Path,
    upload_id: &str,
    number: i32,
    offset: u64,
    len: u64,
    progress: Progress<'_>,
) -> Result<CompletedPart> {
    let body = ByteStream::read_from()
        .path(src)
        .offset(offset)
        .length(Length::Exact(len))
        .build()
        .await
        .with_context(|| format!("cannot read {}", src.display()))?;
    let resp = client
        .upload_part()
        .bucket(bucket)
        .key(key)
        .upload_id(upload_id)
        .part_number(number)
        .body(body)
        .send()
        .await
        .map_err(|e| sdk_err(&format!("upload {key} part {number}"), e))?;
    progress(len);
    Ok(CompletedPart::builder()
        .part_number(number)
        .set_e_tag(resp.e_tag().map(str::to_string))
        .build())
}

pub async fn delete_keys(client: &Client, bucket: &str, keys: &[String]) -> Result<()> {
    for chunk in keys.chunks(1000) {
        let ids = chunk
            .iter()
            .map(|k| ObjectIdentifier::builder().key(k).build())
            .collect::<Result<Vec<_>, _>>()
            .context("invalid object key")?;
        let delete = Delete::builder()
            .set_objects(Some(ids))
            .quiet(true)
            .build()
            .context("invalid delete request")?;
        let resp = client
            .delete_objects()
            .bucket(bucket)
            .delete(delete)
            .send()
            .await
            .map_err(|e| sdk_err("delete", e))?;
        if let Some(first) = resp.errors().first() {
            bail!(
                "delete failed for {} object(s), first: {}: {}",
                resp.errors().len(),
                first.key().unwrap_or("?"),
                first.message().unwrap_or("unknown error"),
            );
        }
    }
    Ok(())
}

/// Percent-encodes a `bucket/key` for the copy source header.
fn copy_source(bucket: &str, key: &str) -> String {
    let mut out = format!("{bucket}/");
    for b in key.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Copies one object on the server, possibly into another bucket of the
/// same account. Nothing passes through this computer.
// ponytail: CopyObject stops at 5 GB; use multipart copy (UploadPartCopy)
// when larger objects must be copied or renamed.
pub async fn copy_object(
    client: &Client,
    from_bucket: &str,
    from: &str,
    to_bucket: &str,
    to: &str,
) -> Result<()> {
    client
        .copy_object()
        .bucket(to_bucket)
        .copy_source(copy_source(from_bucket, from))
        .key(to)
        .send()
        .await
        .map_err(|e| sdk_err(&format!("copy {from}"), e))?;
    Ok(())
}

/// S3 has no rename: copies every object to its new key, then deletes the
/// old ones. A key ending in `/` renames everything under that prefix.
pub async fn rename(client: &Client, bucket: &str, from: &str, to: &str) -> Result<()> {
    let keys: Vec<String> = if from.ends_with('/') {
        let all = list_all(client, bucket, from).await?;
        all.into_iter().map(|(k, ..)| k).collect()
    } else {
        vec![from.to_string()]
    };
    for key in &keys {
        let dest = format!("{to}{}", &key[from.len()..]);
        copy_object(client, bucket, key, bucket, &dest).await?;
    }
    delete_keys(client, bucket, &keys).await
}

/// A link that downloads `key` without credentials until it expires. Made
/// offline: signing needs no request to the server.
pub async fn presign_get(
    client: &Client,
    bucket: &str,
    key: &str,
    expires: Duration,
) -> Result<String> {
    let config = PresigningConfig::expires_in(expires).context("bad expiry")?;
    let req = client
        .get_object()
        .bucket(bucket)
        .key(key)
        .presigned(config)
        .await
        .map_err(|e| sdk_err(&format!("share {key}"), e))?;
    Ok(req.uri().to_string())
}

/// Why `name` is not a valid bucket name, if it is not. The rules every S3
/// server agrees on: 3 to 63 lowercase letters, digits, dots and hyphens,
/// starting and ending with a letter or digit.
pub fn bucket_name_error(name: &str) -> Option<&'static str> {
    let alnum = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    if !(3..=63).contains(&name.len()) {
        Some("A bucket name has 3 to 63 characters.")
    } else if !name.chars().all(|c| alnum(c) || c == '.' || c == '-') {
        Some("A bucket name has only lowercase letters, digits, dots and hyphens.")
    } else if !name.starts_with(alnum) || !name.ends_with(alnum) {
        Some("A bucket name starts and ends with a letter or digit.")
    } else if name.contains("..") {
        Some("A bucket name has no two dots in a row.")
    } else {
        None
    }
}

pub async fn create_bucket(client: &Client, name: &str) -> Result<()> {
    let region = client.config().region().map(|r| r.to_string());
    let mut req = client.create_bucket().bucket(name);
    // AWS wants the region named, except its default one; "auto" is
    // Cloudflare R2's way of saying none.
    if let Some(region) = region.filter(|r| r != "us-east-1" && r != "auto") {
        req = req.create_bucket_configuration(
            CreateBucketConfiguration::builder()
                .location_constraint(BucketLocationConstraint::from(region.as_str()))
                .build(),
        );
    }
    req.send()
        .await
        .map_err(|e| sdk_err(&format!("create bucket {name}"), e))?;
    Ok(())
}

/// Deletes an empty bucket; S3 refuses one that still holds objects.
pub async fn delete_bucket(client: &Client, name: &str) -> Result<()> {
    client
        .delete_bucket()
        .bucket(name)
        .send()
        .await
        .map_err(|e| sdk_err(&format!("delete bucket {name}"), e))?;
    Ok(())
}

/// `key` must end in `/`.
pub async fn create_folder(client: &Client, bucket: &str, key: &str) -> Result<()> {
    client
        .put_object()
        .bucket(bucket)
        .key(key)
        .body(ByteStream::from_static(b""))
        .send()
        .await
        .map_err(|e| sdk_err("create folder", e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_names() {
        assert_eq!(bucket_name_error("my-bucket.2"), None);
        assert_eq!(bucket_name_error("abc"), None);
        assert!(bucket_name_error("ab").is_some());
        assert!(bucket_name_error(&"a".repeat(64)).is_some());
        assert!(bucket_name_error("My-Bucket").is_some());
        assert!(bucket_name_error("my_bucket").is_some());
        assert!(bucket_name_error("-bucket").is_some());
        assert!(bucket_name_error("bucket.").is_some());
        assert!(bucket_name_error("a..b").is_some());
    }

    #[tokio::test]
    async fn presigned_links() {
        let client = build_client(&ServerProfile {
            endpoint: "http://localhost:9000".into(),
            access_key: "ak".into(),
            secret_key: "sk".into(),
            path_style: true,
            ..Default::default()
        });
        let url = presign_get(&client, "data", "a b/c.txt", Duration::from_secs(3600))
            .await
            .unwrap();
        assert!(
            url.starts_with("http://localhost:9000/data/a%20b/c.txt?"),
            "{url}"
        );
        assert!(url.contains("X-Amz-Expires=3600"), "{url}");
        assert!(url.contains("X-Amz-Signature="), "{url}");
        assert!(!url.contains("sk"), "{url}");
    }

    #[test]
    fn content_type_follows_the_extension() {
        assert_eq!(content_type("site/index.html"), "text/html");
        assert_eq!(content_type("a/b/style.CSS"), "text/css");
        assert_eq!(content_type("photo.jpg"), "image/jpeg");
        assert_eq!(content_type("app.js"), "text/javascript");
        assert_eq!(content_type("no-extension"), "application/octet-stream");
        assert_eq!(
            content_type("folder.d/blob.unknownext"),
            "application/octet-stream"
        );
    }
}
