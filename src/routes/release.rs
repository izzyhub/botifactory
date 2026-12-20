use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Path, State},
    http::header,
    http::header::{HeaderMap, HeaderValue, ACCEPT},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use std::io::{Read, Seek, Write};
use tokio_util::io::ReaderStream;

use crate::auth::RequireApiToken;
use crate::configuration::Settings;
use crate::release_ordering::{latest_release, previous_release, ReleaseCandidate};
use crate::routes::error::{conflict_on_unique, APIError, Result};
use crate::validation::{check_firmware_version, parse_version, ResourceName, FIRMWARE_PREFIX};
use axum_typed_multipart::{FieldData, TryFromMultipart, TypedMultipart};
use botifactory_types::{ReleaseBody, ReleaseResponse};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{FromRow, SqlitePool};
use std::fs::create_dir_all;
use std::path::PathBuf;
use std::sync::Arc;
use tempfile::NamedTempFile;

#[derive(Serialize, Deserialize, FromRow, Clone)]
pub struct ReleaseRow {
    pub id: i64,
    pub version: String,
    pub hash: String,
    pub path: PathBuf,
    pub channel_id: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

impl TryFrom<ReleaseRow> for ReleaseResponse {
    type Error = APIError;

    // A malformed version in the database must not panic the handler; it
    // becomes a logged 500 instead.
    fn try_from(row: ReleaseRow) -> Result<Self> {
        Ok(ReleaseResponse {
            id: row.id,
            version: Version::parse(&row.version)?,
            hash: row.hash,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

/// Pairs the rows with parsed versions for `release_ordering`; rows whose
/// stored version does not parse are logged and skipped rather than failing
/// the whole request.
fn release_candidates(rows: &[ReleaseRow]) -> Vec<ReleaseCandidate> {
    rows.iter()
        .filter_map(|row| match Version::parse(&row.version) {
            Ok(version) => Some(ReleaseCandidate {
                id: row.id,
                version,
                created_at: row.created_at,
            }),
            Err(error) => {
                tracing::warn!(
                    "release {} has an unparseable version {:?}: {error}",
                    row.id,
                    row.version
                );
                None
            }
        })
        .collect()
}

#[derive(TryFromMultipart)]
pub struct CreateRelease {
    #[form_data(limit = "128B")]
    version: String,
    #[form_data(limit = "15MiB")]
    binary: FieldData<NamedTempFile>,
}

const MAX_UPLOAD: usize = 15 * 1024 * 1024 + 64 * 1024;

pub fn router() -> Router<(SqlitePool, Arc<Settings>)> {
    Router::new()
        .route(
            "/{project_name}/{channel_name}/current",
            get(show_latest_project_release),
        )
        .route(
            "/{project_name}/{channel_name}/latest",
            get(show_latest_project_release),
        )
        .route(
            "/{project_name}/{channel_name}/previous",
            get(show_previous_project_release),
        )
        .route("/releases/{id}", get(show_project_release))
        .route(
            "/{project_name}/{channel_name}/new",
            post(create_project_release),
        )
        .layer(DefaultBodyLimit::max(MAX_UPLOAD))
}

pub async fn show_latest_project_release(
    headers: HeaderMap,
    Path((project_name, channel_name)): Path<(String, String)>,
    State((db, _settings)): State<(SqlitePool, Arc<Settings>)>,
) -> Result<Response> {
    let rows = sqlx::query_as!(
        ReleaseRow,
        r#"
          select releases.id as id,
            releases.version as version,
            releases.hash as hash,
            releases.path as path,
            releases.channel_id as channel_id,
            releases.created_at as created_at,
            releases.updated_at as updated_at
          from releases
            left join release_channel ON releases.channel_id = release_channel.id
            left join projects ON release_channel.project_id = projects.id
          where projects.name = $1
            and release_channel.name = $2
        "#,
        project_name,
        channel_name
    )
    .fetch_all(&db)
    .await?;

    // Latest is the highest semver, not the newest upload: uploading an old
    // version must not make devices "upgrade" backwards.
    let candidates = release_candidates(&rows);
    let latest = latest_release(&candidates).ok_or(APIError::NotFound)?;
    let release = rows
        .iter()
        .find(|row| row.id == latest.id)
        .cloned()
        .ok_or(APIError::InternalError)?;

    release_response(release, &headers, &project_name).await
}

async fn release_response(
    release: ReleaseRow,
    headers: &HeaderMap,
    project_name: &str,
) -> Result<Response> {
    match headers.get(ACCEPT).map(|x| x.as_bytes()) {
        None | Some(b"*/*") => Ok(Json(ReleaseBody {
            release: release.try_into()?,
        })
        .into_response()),
        Some(b"application/json") => Ok(Json(ReleaseBody {
            release: release.try_into()?,
        })
        .into_response()),
        Some(b"application/octet-stream") => {
            let file = tokio::fs::File::open(release.path.clone())
                .await
                .map_err(|_| APIError::NotFound)?;
            let length = file.metadata().await?.len();
            let stream = ReaderStream::new(file);
            let body = Body::from_stream(stream);
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_str("application/octet-stream")?,
            );
            let filename = format!(
                "{}v{}",
                ResourceName::parse(project_name)?.as_str(),
                parse_version(&release.version)?
            );

            headers.insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_str(&format!("attachment; filename=\"{}\"", filename))?,
            );
            Ok((headers, body).into_response())
        }
        Some(_) => Err(APIError::UnsupportedMediaType),
    }
}

pub async fn show_previous_project_release(
    Path((project_name, channel_name)): Path<(String, String)>,
    State((db, _settings)): State<(SqlitePool, Arc<Settings>)>,
) -> Result<Json<ReleaseBody>> {
    let releases = sqlx::query_as!(
        ReleaseRow,
        r#"
          select releases.id as id,
          releases.version as version,
          releases.hash as hash,
          releases.path as path,
          releases.channel_id as channel_id,
          releases.created_at as created_at,
          releases.updated_at as updated_at
          from releases
          left join release_channel ON releases.channel_id = release_channel.id
          left join projects ON release_channel.project_id = projects.id
          where projects.name = $1
          and release_channel.name = $2
        "#,
        project_name,
        channel_name
    )
    .fetch_all(&db)
    .await?;

    // Previous is the newest release with a version strictly lower than the
    // latest — the release a device would roll back to. With a single release
    // (or every release at the same version) there is nothing to roll back
    // to, so this is a 404.
    let candidates = release_candidates(&releases);
    let previous = previous_release(&candidates).ok_or(APIError::NotFound)?;
    let release = releases
        .iter()
        .find(|row| row.id == previous.id)
        .cloned()
        .ok_or(APIError::InternalError)?;
    Ok(Json(ReleaseBody {
        release: release.try_into()?,
    }))
}

pub async fn show_project_release(
    headers: HeaderMap,
    Path(id): Path<i64>,
    State((db, _settings)): State<(SqlitePool, Arc<Settings>)>,
) -> Result<Response> {
    let release = sqlx::query_as!(
        ReleaseRow,
        r#"
          select id,
          version,
          hash,
          path,
          channel_id,
          created_at,
          updated_at
          from releases
          where id = $1  
        "#,
        id,
    )
    .fetch_optional(&db)
    .await?
    .ok_or(APIError::NotFound)?;

    release_response(release, &headers, "firmware").await
}

pub async fn create_project_release(
    _auth: RequireApiToken,
    Path((project_name, channel_name)): Path<(String, String)>,
    State((db, settings)): State<(SqlitePool, Arc<Settings>)>,
    TypedMultipart(CreateRelease { version, binary }): TypedMultipart<CreateRelease>,
) -> Result<Json<ReleaseBody>> {
    // Only validated names and a server-generated digest reach the filesystem.
    let project_name = ResourceName::parse(&project_name)?;
    let channel_name = ResourceName::parse(&channel_name)?;
    let version = parse_version(&version)?.to_string();

    // Resolve the channel explicitly so bad names are a 404 rather than a
    // NOT NULL constraint failure (500) after the file already landed.
    let channel_name_str = channel_name.as_str();
    let project_name_str = project_name.as_str();
    let channel_id = sqlx::query_scalar!(
        r#"
          select release_channel.id from release_channel
          join projects on release_channel.project_id = projects.id
          where release_channel.name = $1 and projects.name = $2
        "#,
        channel_name_str,
        project_name_str
    )
    .fetch_optional(&db)
    .await?
    .ok_or(APIError::NotFound)?;

    let channel_dir = settings
        .application
        .release_path
        .join(project_name.as_str())
        .join(channel_name.as_str());
    publish(&db, channel_dir, channel_id, version, binary.contents)
        .await
        .map(Json)
}

// Multipart uses the system temp directory, which can be on another mount.
// Stage and sync on the release volume before taking SQLite's writer lock.
fn stage(
    mut upload: NamedTempFile,
    dir: PathBuf,
    version: &str,
) -> Result<(NamedTempFile, String, PathBuf)> {
    upload.rewind()?;
    let mut prefix = Vec::with_capacity(FIRMWARE_PREFIX);
    Read::by_ref(&mut upload)
        .take(FIRMWARE_PREFIX as u64)
        .read_to_end(&mut prefix)?;
    check_firmware_version(&prefix, version)?;
    upload.rewind()?;
    create_dir_all(&dir)?;
    let mut staged = NamedTempFile::new_in(&dir)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 32768];
    loop {
        let n = upload.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        staged.write_all(&buffer[..n])?;
        hasher.update(&buffer[..n]);
    }
    if staged.as_file().metadata()?.len() == 0 {
        return Err(APIError::RequestError);
    }
    staged.as_file().sync_all()?;
    let hash = hex::encode(hasher.finalize());
    let path = dir.join(format!("sha256-{hash}"));
    Ok((staged, hash, path))
}

fn install(staged: NamedTempFile, path: PathBuf) -> Result<()> {
    match staged.persist_noclobber(&path) {
        Ok(_) => {}
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
            // Another version may share these bytes, or a crash may have left
            // an unreferenced object. Never trust an existing name alone.
            let mut existing = std::fs::File::open(&path)?;
            let mut digest = Sha256::new();
            let mut buf = [0; 32768];
            loop {
                let n = existing.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                digest.update(&buf[..n]);
            }
            let expected = format!("sha256-{}", hex::encode(digest.finalize()));
            if path.file_name().and_then(|x| x.to_str()) != Some(&expected) {
                return Err(APIError::InternalError);
            }
        }
        Err(e) => return Err(APIError::PersistBinaryError(e)),
    }
    #[cfg(unix)]
    std::fs::File::open(path.parent().ok_or(APIError::InternalError)?)?.sync_all()?;
    Ok(())
}

async fn publish(
    db: &SqlitePool,
    dir: PathBuf,
    channel_id: i64,
    version: String,
    upload: NamedTempFile,
) -> Result<ReleaseBody> {
    let staged_version = version.clone();
    let (staged, hash, path) =
        tokio::task::spawn_blocking(move || stage(upload, dir, &staged_version))
            .await
            .map_err(|_| APIError::InternalError)??;
    let release_path = path.to_str().ok_or(APIError::InternalError)?;
    let mut tx = db.begin().await?;
    let response = sqlx::query!(
        r#"
          INSERT INTO releases
          (version, hash, path, channel_id) VALUES ($1, $2, $3, $4)
          RETURNING id, version, hash, created_at, updated_at
        "#,
        version,
        hash,
        release_path,
        channel_id
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(conflict_on_unique)?;
    let id = response.id.ok_or(APIError::InternalError)?;

    // The insert reserves the version but readers cannot see it until commit.
    // On failure or cancellation SQLx rolls back. A file left by an uncertain
    // commit is immutable and reusable by digest, never a dangling DB row.
    tokio::task::spawn_blocking(move || install(staged, path))
        .await
        .map_err(|_| APIError::InternalError)??;
    tx.commit().await?;

    let release = ReleaseResponse {
        id,
        version: Version::parse(&response.version)?,
        hash: response.hash,
        created_at: response.created_at,
        updated_at: response.updated_at,
    };

    Ok(ReleaseBody { release })
}

#[cfg(test)]
mod publication_tests {
    use super::*;

    fn upload(data: &[u8]) -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(data).unwrap();
        f
    }

    #[tokio::test]
    async fn concurrent_publishers_cannot_replace_the_winner() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("files");
        let db = SqlitePool::connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(root.path().join("test.db"))
                .create_if_missing(true)
                .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal),
        )
        .await
        .unwrap();
        sqlx::migrate!("./migrations").run(&db).await.unwrap();
        let (first, second) = tokio::join!(
            publish(&db, dir.clone(), 1, "1.2.3".into(), upload(b"first")),
            publish(&db, dir.clone(), 1, "1.2.3".into(), upload(b"second"))
        );
        let (winner, bytes) = match (first, second) {
            (Ok(r), Err(APIError::Conflict)) => (r, b"first".as_slice()),
            (Err(APIError::Conflict), Ok(r)) => (r, b"second".as_slice()),
            pair => panic!("unexpected publication result: {pair:?}"),
        };
        let rows: Vec<(String, String)> = sqlx::query_as("SELECT hash, path FROM releases")
            .fetch_all(&db)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, hex::encode(Sha256::digest(bytes)));
        assert_eq!(winner.release.hash, rows[0].0);
        assert_eq!(std::fs::read(&rows[0].1).unwrap(), bytes);
        publish(&db, dir.clone(), 1, "1.2.4".into(), upload(bytes))
            .await
            .unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // A newer publication cannot change a download pinned by metadata ID.
        publish(&db, dir, 1, "2.0.0".into(), upload(b"newer"))
            .await
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/octet-stream"));
        let response = show_project_release(
            headers,
            Path(winner.release.id),
            State((db, Arc::new(Settings::default()))),
        )
        .await
        .unwrap();
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            bytes.len().to_string()
        );
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 64)
                .await
                .unwrap(),
            bytes
        );
    }

    #[tokio::test]
    async fn failed_install_does_not_publish_or_overwrite() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_owned();
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&db).await.unwrap();
        let path = dir.join(format!("sha256-{}", hex::encode(Sha256::digest(b"new"))));
        std::fs::write(&path, b"unexpected").unwrap();
        assert!(publish(&db, dir.clone(), 1, "1.0.0".into(), upload(b"new"))
            .await
            .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"unexpected");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM releases")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(count, 0);
        std::fs::remove_file(path).unwrap();
        publish(&db, dir, 1, "1.0.0".into(), upload(b"new"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn mismatched_firmware_version_is_not_published() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("files");
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&db).await.unwrap();
        let mut image = [0u8; 200];
        image[0] = 0xe9;
        image[32..36].copy_from_slice(&0xabcd_5432u32.to_le_bytes());
        image[48..53].copy_from_slice(b"0.2.0");
        let error = publish(&db, dir.clone(), 1, "0.2.1".into(), upload(&image))
            .await
            .unwrap_err();
        assert_eq!(
            error.into_response().status(),
            axum::http::StatusCode::BAD_REQUEST
        );
        assert!(!dir.exists());
        let release = publish(&db, dir.clone(), 1, "0.2.0".into(), upload(&image))
            .await
            .unwrap();
        // The whole upload is stored, including the inspected prefix.
        assert_eq!(release.release.hash, hex::encode(Sha256::digest(image)));
        let stored = dir.join(format!("sha256-{}", release.release.hash));
        assert_eq!(std::fs::read(stored).unwrap(), image);
    }

    #[tokio::test]
    async fn multipart_post_conflicts_and_latest_serves_metadata() {
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let root = tempfile::tempdir().unwrap();
        let mut settings = Settings::default();
        settings.application.release_path = root.path().into();
        settings.application.api_token = Some("test-only".into());
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&db).await.unwrap();
        let app = crate::routes::api_router().with_state((db, Arc::new(settings)));
        let request = || {
            Request::post("/BB%20bot/stable/new")
            .header(header::AUTHORIZATION, "Bearer test-only")
            .header(header::CONTENT_TYPE, "multipart/form-data; boundary=demo")
            .body(Body::from(concat!(
                "--demo\r\nContent-Disposition: form-data; name=\"version\"\r\n\r\n1.0.0\r\n",
                "--demo\r\nContent-Disposition: form-data; name=\"binary\"; filename=\"test.bin\"\r\n",
                "Content-Type: application/octet-stream\r\n\r\nfirmware\r\n--demo--\r\n"
            ))).unwrap()
        };
        let (a, b) = tokio::join!(
            app.clone().oneshot(request()),
            app.clone().oneshot(request())
        );
        let mut statuses = [a.unwrap().status(), b.unwrap().status()];
        statuses.sort();
        assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
        let latest = Request::get("/BB%20bot/stable/latest")
            .header(ACCEPT, "application/json")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(latest).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert!(std::str::from_utf8(&body)
            .unwrap()
            .contains(&hex::encode(Sha256::digest(b"firmware"))));
    }
}
