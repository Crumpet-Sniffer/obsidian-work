use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Path, Query, Request, State},
    http::{header, HeaderValue},
    response::{IntoResponse, Redirect},
};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::Deserialize;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::{
    auth::CurrentUser,
    db::VaultRow,
    errors::{AppError, AppResult},
    markdown::{self, RenderCtx},
    security::FILE_CSP,
    templates::{fmt_ts, render, Backlink, GraphPage, OriginalPage, HomePage, NotePage, PageCtx, SearchHit, SearchPage, VaultCard},
    vault::{self, is_valid_id, Kind, VaultIndex},
    AppState,
};

const MAX_NOTE_BYTES: u64 = 5 * 1024 * 1024;

/// Load a vault for a signed-in user. Admins can open every vault; standard users only the ones chosen for their
/// account (to others it does not exist). Whoever can open a vault can edit it; only administrators can delete one.
pub async fn authorize(st: &AppState, user: &CurrentUser, id: &str) -> AppResult<VaultRow> {
    if !is_valid_id(id) {
        return Err(AppError::NotFound);
    }
    if !user.is_admin && !st.db.has_vault_access(user.id, id.to_string()).await? {
        return Err(AppError::NotFound);
    }
    st.db.get_vault(id.to_string()).await?.ok_or(AppError::NotFound)
}

/// The vaults an account can open, by name.
pub async fn vaults_for(st: &AppState, user: &CurrentUser) -> AppResult<Vec<VaultRow>> {
    let mut vaults = st.db.list_vaults().await?;
    if !user.is_admin {
        let mine = st.db.vault_ids_of(user.id).await?;
        vaults.retain(|v| mine.contains(&v.id));
    }
    Ok(vaults)
}

pub async fn index_for(st: &AppState, id: &str) -> AppResult<Arc<VaultIndex>> {
    if let Some(idx) = st.indexes.read().unwrap_or_else(|e| e.into_inner()).get(id) {
        return Ok(idx.clone());
    }
    let root = st.cfg.vaults_dir().join(id);
    let idx = Arc::new(tokio::task::spawn_blocking(move || VaultIndex::build(&root)).await??);
    st.indexes.write().unwrap_or_else(|e| e.into_inner()).insert(id.to_string(), idx.clone());
    Ok(idx)
}

pub async fn home(State(st): State<AppState>, user: CurrentUser) -> AppResult {
    let vaults = vaults_for(&st, &user).await?;
    Ok(render(&HomePage {
        page: PageCtx::for_user(&user),
        vaults: vaults
            .into_iter()
            .map(|v| VaultCard {
                id: v.id,
                name: v.name,
                description: v.description,
                files: v.file_count,
                updated: fmt_ts(v.updated_at),
            })
            .collect(),
    }))
}

pub async fn vault_home(State(st): State<AppState>, user: CurrentUser, Path(id): Path<String>) -> AppResult {
    let v = authorize(&st, &user, &id).await?;
    let idx = index_for(&st, &v.id).await?;
    match idx.home_note() {
        Some(note) => Ok(Redirect::to(&vault::note_url(&v.id, note)).into_response()),
        None => Ok(render(&NotePage {
            page: PageCtx::for_user(&user),
            vault_id: v.id.clone(),
            vault_name: v.name,
            path: String::new(),
            nonce: String::new(),
            title: "Empty vault".into(),
            folder: String::new(),
            tree_html: idx.tree_html(&v.id, None),
            content_html: "<p>This vault has no notes yet.</p>".into(),
            raw_url: String::new(),
            graph_url: String::new(),
            conn_html: String::new(),
            original_url: String::new(),
            backlinks: Vec::new(),
            properties_html: String::new(),
        })),
    }
}

pub async fn note(State(st): State<AppState>, user: CurrentUser, Path((id, path)): Path<(String, String)>) -> AppResult {
    let v = authorize(&st, &user, &id).await?;
    let idx = index_for(&st, &v.id).await?;
    let disk = idx.disk_path(&path).ok_or(AppError::NotFound)?;
    if !vault::is_note(&path) {
        return Ok(Redirect::to(&vault::file_url(&v.id, &path)).into_response());
    }
    let meta = tokio::fs::metadata(&disk).await.map_err(|_| AppError::NotFound)?;
    let (content_html, conn_html, source, properties_html) = if meta.len() > MAX_NOTE_BYTES {
        ("<p>This note is too large to display. Use “Download .md” instead.</p>".to_string(), String::new(), None, String::new())
    } else {
        let bytes = tokio::fs::read(&disk).await?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let (vid, idx2) = (v.id.clone(), idx.clone());
        tokio::task::spawn_blocking(move || {
            let ctx = RenderCtx { vault_id: &vid, index: &idx2 };
            let source = markdown::frontmatter_source(&text);
            // The Connections block (topics, related notes) goes to the side panel, not the page body.
            let (main, conn) = markdown::split_connections(&text);
            let conn_html = conn.map(|c| markdown::render(&c, &ctx)).unwrap_or_default();
            (markdown::render(&main, &ctx), conn_html, source, markdown::render_properties(&text, &ctx))
        })
        .await?
    };
    let original_url = source
        .and_then(|s| idx.resolve(&s).filter(|o| vault::is_office(o)).map(|o| vault::office_url(&v.id, o)))
        .unwrap_or_default();
    let backlinks = backlinks_for(&idx, &v.id, &path).await?;
    let (folder, file) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
    let nonce = crate::auth::random_token(16);
    let mut res = render(&NotePage {
        page: PageCtx::for_user(&user),
        vault_id: v.id.clone(),
        vault_name: v.name.clone(),
        path: path.clone(),
        nonce: nonce.clone(),
        title: file.strip_suffix(".md").unwrap_or(file).to_string(),
        folder: folder.replace('/', " / "),
        tree_html: idx.tree_html(&v.id, Some(&path)),
        content_html,
        raw_url: vault::file_url(&v.id, &path),
        graph_url: format!("/v/{}/graph?focus={}", v.id, utf8_percent_encode(&path, NON_ALPHANUMERIC)),
        conn_html,
        original_url,
        backlinks,
        properties_html,
    });
    if let Ok(v) = HeaderValue::from_str(&crate::security::nonce_csp(&nonce)) {
        res.headers_mut().insert(header::CONTENT_SECURITY_POLICY, v);
    }
    Ok(res)
}

/// Notes that link to `path`, for the Connections panel.
async fn backlinks_for(idx: &Arc<VaultIndex>, vault_id: &str, path: &str) -> Result<Vec<Backlink>, AppError> {
    let idx2 = idx.clone();
    let links = tokio::task::spawn_blocking(move || idx2.links()).await?;
    let mut out: Vec<Backlink> = links
        .backlinks
        .get(path)
        .map(|v| v.as_slice())
        .unwrap_or_default()
        .iter()
        .map(|n| {
            let (folder, file) = n.rsplit_once('/').unwrap_or(("", n.as_str()));
            Backlink {
                url: vault::note_url(vault_id, n),
                title: file.strip_suffix(".md").unwrap_or(file).to_string(),
                folder: folder.replace('/', " / "),
            }
        })
        .collect();
    out.sort_by_key(|b| b.title.to_lowercase());
    out.truncate(100);
    Ok(out)
}

/// Viewer for a Word/PowerPoint original. The document itself is rendered in the browser by /static/office.js.
pub async fn original(State(st): State<AppState>, user: CurrentUser, Path((id, path)): Path<(String, String)>) -> AppResult {
    let v = authorize(&st, &user, &id).await?;
    let idx = index_for(&st, &v.id).await?;
    if !vault::is_office(&path) || !idx.contains(&path) {
        return Err(AppError::NotFound);
    }
    let idx2 = idx.clone();
    let links = tokio::task::spawn_blocking(move || idx2.links()).await?;
    let note = links.note_for_original.get(&path).cloned();
    let (conn_html, backlinks, note_url) = match &note {
        Some(n) => {
            let bytes = tokio::fs::read(idx.disk_path(n).ok_or(AppError::NotFound)?).await?;
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let (vid, idx2) = (v.id.clone(), idx.clone());
            let conn = tokio::task::spawn_blocking(move || {
                markdown::split_connections(&text)
                    .1
                    .map(|c| markdown::render(&c, &RenderCtx { vault_id: &vid, index: &idx2 }))
                    .unwrap_or_default()
            })
            .await?;
            (conn, backlinks_for(&idx, &v.id, n).await?, vault::note_url(&v.id, n))
        }
        None => (String::new(), Vec::new(), String::new()),
    };
    let file_name = path.rsplit('/').next().unwrap_or(&path);
    let mut res = render(&OriginalPage {
        page: PageCtx::for_user(&user),
        vault_id: v.id.clone(),
        vault_name: v.name.clone(),
        title: file_name.to_string(),
        kind: if path.to_ascii_lowercase().ends_with(".pptx") { "pptx" } else { "docx" }.to_string(),
        tree_html: idx.tree_html(&v.id, Some(&path)),
        file_url: vault::file_url(&v.id, &path),
        note_url,
        conn_html,
        backlinks,
    });
    // The document renderer injects style rules and blob: images; scripts stay limited to this origin.
    res.headers_mut().insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(crate::security::OFFICE_CSP));
    Ok(res)
}

pub async fn file(
    State(st): State<AppState>,
    user: CurrentUser,
    Path((id, path)): Path<(String, String)>,
    req: Request,
) -> AppResult {
    let v = authorize(&st, &user, &id).await?;
    let idx = index_for(&st, &v.id).await?;
    let disk = idx.disk_path(&path).ok_or(AppError::NotFound)?;
    let (mime, kind) = vault::mime_for(&path).ok_or(AppError::NotFound)?;

    let res = ServeFile::new(disk).oneshot(req).await.map_err(|e| AppError::Internal(e.into()))?;
    let mut res = res.map(Body::new);
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=600"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    // Browsers refuse to render PDFs in a sandboxed CSP, and PDFs cannot run page script anyway.
    if !matches!(kind, Kind::Pdf) {
        h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(FILE_CSP));
    } else {
        // A PDF may be framed by this site's own pages (beside a retrieval quiz), never by another site's.
        h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(crate::security::PDF_CSP));
        h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("SAMEORIGIN"));
    }
    let name = path.rsplit('/').next().unwrap_or("file");
    let inline = matches!(kind, Kind::Image | Kind::Audio | Kind::Video | Kind::Pdf);
    let disposition = format!(
        "{}; filename*=UTF-8''{}",
        if inline { "inline" } else { "attachment" },
        utf8_percent_encode(name, NON_ALPHANUMERIC)
    );
    if let Ok(v) = HeaderValue::from_str(&disposition) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(res)
}

#[derive(Deserialize)]
pub struct GraphQuery {
    #[serde(default)]
    focus: String,
}

pub async fn graph_page(
    State(st): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
    Query(GraphQuery { focus }): Query<GraphQuery>,
) -> AppResult {
    let v = authorize(&st, &user, &id).await?;
    let idx = index_for(&st, &v.id).await?;
    let focus = if idx.contains(&focus) { focus } else { String::new() };
    Ok(render(&GraphPage {
        page: PageCtx::for_user(&user),
        vault_id: v.id.clone(),
        vault_name: v.name,
        tree_html: idx.tree_html(&v.id, (!focus.is_empty()).then_some(focus.as_str())),
        focus,
        topics_folder: crate::handlers::ingest::Settings::load(&st.db).await?.topics,
    }))
}

pub async fn graph_json(State(st): State<AppState>, user: CurrentUser, Path(id): Path<String>) -> AppResult {
    let v = authorize(&st, &user, &id).await?;
    let idx = index_for(&st, &v.id).await?;
    let json = tokio::task::spawn_blocking(move || idx.graph_json(&v.id)).await?;
    Ok(([(header::CONTENT_TYPE, "application/json")], json.as_str().to_owned()).into_response())
}

#[derive(Deserialize)]
pub struct SearchQuery {
    #[serde(default)]
    q: String,
}

pub async fn search(
    State(st): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
    Query(SearchQuery { q }): Query<SearchQuery>,
) -> AppResult {
    let v = authorize(&st, &user, &id).await?;
    let idx = index_for(&st, &v.id).await?;
    let q: String = q.trim().chars().take(100).collect();
    let (results, truncated) = if q.chars().count() >= 2 {
        let (idx2, q2, vid) = (idx.clone(), q.clone(), v.id.clone());
        tokio::task::spawn_blocking(move || run_search(&idx2, &vid, &q2)).await?
    } else {
        (Vec::new(), false)
    };
    Ok(render(&SearchPage {
        page: PageCtx::for_user(&user),
        vault_id: v.id.clone(),
        vault_name: v.name,
        tree_html: idx.tree_html(&v.id, None),
        q,
        results,
        truncated,
    }))
}

fn run_search(idx: &VaultIndex, vault_id: &str, q: &str) -> (Vec<SearchHit>, bool) {
    let (hits, truncated) = crate::search::search(idx, q, 50);
    let hits = hits
        .into_iter()
        .map(|h| {
            let s = h.snippets.into_iter().next();
            SearchHit {
                url: vault::note_url(vault_id, &h.path),
                title: h.title,
                folder: h.folder,
                before: s.as_ref().map(|s| s.before.clone()).unwrap_or_default(),
                matched: s.as_ref().map(|s| s.matched.clone()).unwrap_or_default(),
                after: s.map(|s| s.after).unwrap_or_default(),
            }
        })
        .collect();
    (hits, truncated)
}

/// The page a new tab opens: quick actions (create a note, go to a file, recent files).
pub async fn new_tab(State(st): State<AppState>, user: CurrentUser, Path(id): Path<String>) -> AppResult {
    let v = authorize(&st, &user, &id).await?;
    let idx = index_for(&st, &v.id).await?;
    Ok(render(&crate::templates::NewTabPage {
        page: PageCtx::for_user(&user),
        vault_id: v.id.clone(),
        vault_name: v.name,
        tree_html: idx.tree_html(&v.id, None),
    }))
}
