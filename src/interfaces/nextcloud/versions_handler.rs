//! `/remote.php/dav/versions/{user}/…`: file history as NextCloud clients
//! read it.
//!
//! ```text
//! PROPFIND  versions/{fileid}          the file's versions
//! PROPFIND  versions/{fileid}/{name}   one of them
//! GET/HEAD  versions/{fileid}/{name}   its bytes
//! MOVE/COPY versions/{fileid}/{name}   Destination: restore/…  → restore it
//! ```
//!
//! A second door to `FileVersionService`, with no rules of its own: who may
//! read or restore, quota, and the fact that a restore is an ordinary save
//! are the service's (`docs/architecture/file-versions.md`).
//!
//! **A version's name is its content time in epoch seconds.** That is
//! NextCloud's own naming, and clients rely on it: they rebuild the name
//! from `d:getlastmodified` instead of keeping the href. Two versions can
//! share a second here, so those carry their id too (`{secs}-{id8}`), and
//! the bare seconds then name neither: refusing beats restoring the other
//! one.
//!
//! `{fileid}` is the numeric `oc:fileid`. It comes from one sequence for
//! the whole instance, so it can be guessed. An id of another tenant is
//! hidden by row-level security and answers like one that was never
//! issued; the audit log says which it was.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    body::Body,
    http::{HeaderMap, HeaderName, Request, StatusCode, header},
    response::Response,
};
use quick_xml::{
    Writer,
    events::{BytesEnd, BytesStart, Event},
};
use uuid::Uuid;

use crate::application::dtos::file_version_dto::FileVersionDto;
use crate::application::ports::file_ports::FileRetrievalUseCase;
use crate::application::services::file_version_service::FileVersionService;
use crate::application::services::nextcloud_file_id_service::RefusedId;
use crate::common::di::AppState;
use crate::common::errors::{DomainError, ErrorKind};
use crate::domain::repositories::drive_repository::DriveRepository;
use crate::domain::services::authorization::Subject;
use crate::interfaces::api::handlers::file_version_handler::version_content_response;
use crate::interfaces::api::handlers::webdav_handler::enforce_native_lock;
use crate::interfaces::errors::AppError;
use crate::interfaces::nextcloud::session::{NcSession, SharedNcSession};
use crate::interfaces::nextcloud::webdav_handler::{
    extract_dav_subpath_from_dest, with_nc_write_headers, write_date_element, write_etag_element,
    write_text_element,
};

const HEADER_DAV: HeaderName = HeaderName::from_static("dav");

/// `subpath` is everything after `/remote.php/dav/versions/{user}/`.
pub async fn handle_nc_versions(
    state: Arc<AppState>,
    req: Request<Body>,
    session: SharedNcSession,
    subpath: String,
) -> Result<Response<Body>, AppError> {
    // The body is never read, and holding it across an await would make
    // the future not `Send`.
    let (parts, _) = req.into_parts();
    let (method, headers) = (parts.method.as_str(), &parts.headers);
    if method == "OPTIONS" {
        return Ok(empty(StatusCode::OK)
            .header(HEADER_DAV, "1, 3")
            .header(header::ALLOW, "OPTIONS, GET, HEAD, PROPFIND, COPY, MOVE")
            .body(Body::empty())
            .unwrap());
    }

    // Versioning switched off reads as "no such file": there is no history
    // to tell apart from an empty one.
    let Some(versions) = state.applications.file_version_service.clone() else {
        return Err(not_found());
    };
    let (nc_id, name) = match subpath
        .trim_matches('/')
        .split('/')
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["versions", file] => (parse_nc_id(file)?, None),
        ["versions", file, name] => (parse_nc_id(file)?, Some(name.to_string())),
        _ => return Err(not_found()),
    };

    match (method, name) {
        ("PROPFIND", name) => {
            let depth0 = headers.get("depth").is_some_and(|v| v.as_bytes() == b"0");
            let file_id = resolve_file(&state, &session, nc_id).await?;
            let listed = list(&versions, &session, &file_id).await?;
            let (root, shown) = match name {
                Some(name) => (false, vec![pick(listed, &name)?]),
                None if depth0 => (true, Vec::new()),
                None => (true, listed),
            };
            multistatus(&session.raw_username, nc_id, root, &shown)
        }
        ("GET" | "HEAD", Some(name)) => {
            let head = method == "HEAD";
            let file_id = resolve_file(&state, &session, nc_id).await?;
            let (_, version) = pick(list(&versions, &session, &file_id).await?, &name)?;
            let content = versions
                .content_with_perms(session.user.id, &file_id, &version.id)
                .await
                .map_err(refused)?;
            let response = version_content_response(content)?;
            Ok(if head {
                response.map(|_| Body::empty())
            } else {
                response
            })
        }
        ("COPY" | "MOVE", Some(name)) => {
            restore(&state, &versions, headers, &session, nc_id, &name).await
        }
        _ => Ok(empty(StatusCode::METHOD_NOT_ALLOWED)
            .body(Body::empty())
            .unwrap()),
    }
}

/// MOVE or COPY a version onto `restore/`: make it the current content.
/// The version itself stays in the history either way.
async fn restore(
    state: &AppState,
    versions: &FileVersionService,
    headers: &HeaderMap,
    session: &NcSession,
    nc_id: i64,
    name: &str,
) -> Result<Response<Body>, AppError> {
    let onto_restore = headers
        .get("destination")
        .and_then(|v| v.to_str().ok())
        .and_then(|d| extract_dav_subpath_from_dest(d, "versions", &session.raw_username))
        .is_some_and(|sub| sub == "restore" || sub.starts_with("restore/"));
    if !onto_restore {
        return Err(AppError::bad_request(
            "A version can only be moved onto the restore collection",
        ));
    }

    let file_id = resolve_file(state, session, nc_id).await?;
    let (_, version) = pick(list(versions, session, &file_id).await?, name)?;

    // A restore writes the file, so a LOCK on it holds here as it does for
    // a PUT.
    let file = state
        .applications
        .file_retrieval_service
        .get_file_with_perms(&file_id, Subject::User(session.user.id))
        .await
        .map_err(refused)?;
    let folder = file
        .folder_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(|| AppError::internal_error("a versioned file has no folder"))?;
    let drive_id = state
        .drive_repo
        .drive_id_for_folder(folder)
        .await
        .map_err(|e| AppError::internal_error(format!("drive of a versioned file: {e}")))?;
    if let Some(locked) = enforce_native_lock(
        &state.webdav_lock_store,
        drive_id,
        headers.get("If").and_then(|v| v.to_str().ok()),
        &file.path,
        Some(&file.etag),
    ) {
        return Ok(locked);
    }

    let restored = versions
        .restore_with_perms(session.user.id, &file_id, &version.id)
        .await
        .map_err(refused)?;
    Ok(with_nc_write_headers(
        empty(StatusCode::CREATED),
        &restored,
        None,
        state.nextcloud.as_ref().map(|n| &n.file_ids),
    )
    .await
    .body(Body::empty())
    .unwrap())
}

fn empty(status: StatusCode) -> axum::http::response::Builder {
    Response::builder().status(status)
}

/// The one 404 of this surface: unknown id, another tenant's id, a file the
/// caller may not read and a version that is gone all read the same.
fn not_found() -> AppError {
    AppError::not_found("Version not found")
}

fn refused(e: DomainError) -> AppError {
    match e.kind {
        ErrorKind::NotFound => not_found(),
        _ => AppError::from(e),
    }
}

fn parse_nc_id(raw: &str) -> Result<i64, AppError> {
    raw.parse().map_err(|_| not_found())
}

/// The file behind a numeric id, when the current tenant has one.
async fn resolve_file(
    state: &AppState,
    session: &NcSession,
    nc_id: i64,
) -> Result<String, AppError> {
    let file_ids = &state
        .nextcloud
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Nextcloud services unavailable"))?
        .file_ids;
    file_ids.get_oxicloud_id(nc_id).await.map_err(|e| {
        if e.kind == ErrorKind::NotFound {
            file_ids.audit_refused(session.user.id, "versions", RefusedId::Numeric(nc_id));
        }
        refused(e)
    })
}

/// A version under the name this surface gives it.
type Named = (String, FileVersionDto);

async fn list(
    versions: &FileVersionService,
    session: &NcSession,
    file_id: &str,
) -> Result<Vec<Named>, AppError> {
    Ok(name_versions(
        versions
            .list_with_perms(session.user.id, file_id)
            .await
            .map_err(refused)?,
    ))
}

fn name_versions(versions: Vec<FileVersionDto>) -> Vec<Named> {
    let mut per_second: HashMap<i64, usize> = HashMap::new();
    for v in &versions {
        *per_second.entry(v.modified_at.timestamp()).or_default() += 1;
    }
    versions
        .into_iter()
        .map(|v| {
            let secs = v.modified_at.timestamp();
            let name = if per_second[&secs] == 1 {
                secs.to_string()
            } else {
                format!("{secs}-{}", v.id.get(..8).unwrap_or(&v.id))
            };
            (name, v)
        })
        .collect()
}

fn pick(listed: Vec<Named>, name: &str) -> Result<Named, AppError> {
    listed
        .into_iter()
        .find(|(n, _)| n == name)
        .ok_or_else(not_found)
}

fn multistatus(
    username: &str,
    nc_id: i64,
    root: bool,
    versions: &[Named],
) -> Result<Response<Body>, AppError> {
    let mut buf = Vec::with_capacity(512 + versions.len() * 640);
    write_multistatus(&mut buf, username, nc_id, root, versions)
        .map_err(|e| AppError::internal_error(format!("XML generation failed: {e}")))?;
    Ok(empty(StatusCode::MULTI_STATUS)
        .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
        .body(Body::from(buf))
        .unwrap())
}

fn write_multistatus<W: std::io::Write>(
    writer: W,
    username: &str,
    nc_id: i64,
    root: bool,
    versions: &[Named],
) -> Result<(), String> {
    let mut xml = Writer::new(writer);
    let open = |xml: &mut Writer<W>, tag: &str| {
        xml.write_event(Event::Start(BytesStart::new(tag)))
            .map_err(|e| e.to_string())
    };
    let close = |xml: &mut Writer<W>, tag: &str| {
        xml.write_event(Event::End(BytesEnd::new(tag)))
            .map_err(|e| e.to_string())
    };
    let base = format!(
        "{}/remote.php/dav/versions/{}/versions/{}/",
        crate::common::config::server_base_path(),
        username,
        nc_id
    );

    let mut ms = BytesStart::new("d:multistatus");
    ms.push_attribute(("xmlns:d", "DAV:"));
    ms.push_attribute(("xmlns:oc", "http://owncloud.org/ns"));
    ms.push_attribute(("xmlns:nc", "http://nextcloud.org/ns"));
    xml.write_event(Event::Start(ms))
        .map_err(|e| e.to_string())?;

    if root {
        open(&mut xml, "d:response")?;
        write_text_element(&mut xml, "d:href", &base)?;
        open(&mut xml, "d:propstat")?;
        open(&mut xml, "d:prop")?;
        open(&mut xml, "d:resourcetype")?;
        xml.write_event(Event::Empty(BytesStart::new("d:collection")))
            .map_err(|e| e.to_string())?;
        close(&mut xml, "d:resourcetype")?;
        close(&mut xml, "d:prop")?;
        write_text_element(&mut xml, "d:status", "HTTP/1.1 200 OK")?;
        close(&mut xml, "d:propstat")?;
        close(&mut xml, "d:response")?;
    }
    for (name, v) in versions {
        open(&mut xml, "d:response")?;
        write_text_element(&mut xml, "d:href", &format!("{base}{name}"))?;
        open(&mut xml, "d:propstat")?;
        open(&mut xml, "d:prop")?;
        xml.write_event(Event::Empty(BytesStart::new("d:resourcetype")))
            .map_err(|e| e.to_string())?;
        write_text_element(&mut xml, "d:getcontentlength", &v.size.to_string())?;
        write_text_element(&mut xml, "d:getcontenttype", &v.mime_type)?;
        write_date_element(
            &mut xml,
            "d:getlastmodified",
            v.modified_at.timestamp(),
            true,
        )?;
        write_etag_element(&mut xml, "d:getetag", &v.content_hash)?;
        write_text_element(&mut xml, "oc:size", &v.size.to_string())?;
        write_text_element(&mut xml, "nc:version-label", "")?;
        write_text_element(&mut xml, "nc:has-preview", "false")?;
        close(&mut xml, "d:prop")?;
        write_text_element(&mut xml, "d:status", "HTTP/1.1 200 OK")?;
        close(&mut xml, "d:propstat")?;
        close(&mut xml, "d:response")?;
    }
    close(&mut xml, "d:multistatus")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};

    fn version(id: &str, secs: i64) -> FileVersionDto {
        let at = DateTime::<Utc>::from_timestamp(secs, 250_000_000).unwrap();
        FileVersionDto {
            id: id.to_string(),
            file_id: "f".into(),
            size: 3,
            mime_type: "text/plain".into(),
            content_hash: "abc".into(),
            modified_at: at,
            modified_by: None,
            superseded_at: at,
            superseded_by: None,
        }
    }

    /// Clients rebuild a version's name from its modification time, so the
    /// name IS the time, and two versions of one second must not answer to
    /// it: picking one of them would restore content the user did not ask
    /// for.
    #[test]
    fn a_version_is_named_by_its_second_unless_two_share_it() {
        let listed = name_versions(vec![
            version("aaaaaaaa-0000-4000-8000-000000000001", 200),
            version("bbbbbbbb-0000-4000-8000-000000000002", 100),
            version("cccccccc-0000-4000-8000-000000000003", 100),
        ]);
        let names: Vec<&str> = listed.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["200", "100-bbbbbbbb", "100-cccccccc"]);
        assert!(pick(listed.clone(), "100").is_err());
        assert!(pick(listed.clone(), "aaaaaaaa-0000-4000-8000-000000000001").is_err());
        let (_, v) = pick(listed, "100-cccccccc").unwrap();
        assert!(v.id.starts_with("cccccccc"));
    }

    #[test]
    fn the_listing_is_well_formed_and_addresses_each_version() {
        let mut buf = Vec::new();
        write_multistatus(
            &mut buf,
            "alice",
            7,
            true,
            &name_versions(vec![version("aaaaaaaa-1", 200)]),
        )
        .unwrap();
        let xml = String::from_utf8(buf).unwrap();
        assert!(xml.contains("<d:href>/remote.php/dav/versions/alice/versions/7/</d:href>"));
        assert!(xml.contains("<d:href>/remote.php/dav/versions/alice/versions/7/200</d:href>"));
        assert!(xml.contains("<d:getcontentlength>3</d:getcontentlength>"));
        assert!(xml.ends_with("</d:multistatus>"));
    }
}
