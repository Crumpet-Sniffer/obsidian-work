//! Homework: a quiz, test, retrieval task or set of past paper questions that an admin sets for a vault, for every
//! standard user who can open it, to be handed in by a date.
//!
//! The questions are written or chosen once, when the work is set, so everyone answers the same ones and their
//! scores can be compared. A user's go at it is an ordinary practice session (answered and marked on the Practice
//! page), made when they start it and linked here; its score is read from the session, so it stays right if an
//! answer is marked again. There is one go each, and answers cannot be checked before handing in.

use std::collections::{HashMap, HashSet};

use axum::{
    extract::{Path, Query, State},
    http::HeaderMap,
    response::{IntoResponse, Redirect},
    Form, Json,
};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    auth::{AdminUser, ClientIp, CurrentUser},
    db::{now, Db},
    errors::{AppError, AppResult},
    handlers::{
        auth::CsrfForm,
        edit::{check_csrf, ok, ApiErr, ApiResult},
        ingest::Settings,
        practice::{self as ph, GenerateBody, Generation, ResourceJob},
        vaults::{authorize, index_for, vaults_for},
    },
    practice::{Question, Session},
    templates::{render, HomeworkItem, HomeworkPage, HomeworkSetPage, PageCtx},
    AppState,
};

const KINDS: &[(&str, &str)] = &[("quiz", "Quiz"), ("test", "Test"), ("retrieval", "Retrieval task"), ("past_paper", "Past paper questions")];
const MAX_PAPER_QUESTIONS: usize = 50;

fn kind_label(kind: &str) -> &'static str {
    KINDS.iter().find(|k| k.0 == kind).map(|k| k.1).unwrap_or("Homework")
}

// ---------------------------------------------------------------- storage

#[derive(Clone, Debug)]
pub struct Homework {
    pub id: String,
    pub vault_id: String,
    pub set_by: i64,
    pub title: String,
    pub kind: String,
    pub instructions: String,
    pub due_at: i64,
    pub settings: Value,
    pub question_ids: Vec<i64>,
    /// "generating" while Claude writes the questions, then "ready" (users can see it) or "failed".
    pub status: String,
    pub error: String,
    pub created_at: i64,
}

const H_COLS: &str = "id, vault_id, set_by, title, kind, instructions, due_at, settings, question_ids, status, error, created_at";

fn h_row(r: &rusqlite::Row) -> rusqlite::Result<Homework> {
    Ok(Homework {
        id: r.get(0)?,
        vault_id: r.get(1)?,
        set_by: r.get(2)?,
        title: r.get(3)?,
        kind: r.get(4)?,
        instructions: r.get(5)?,
        due_at: r.get(6)?,
        settings: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or(json!({})),
        question_ids: serde_json::from_str(&r.get::<_, String>(8)?).unwrap_or_default(),
        status: r.get(9)?,
        error: r.get(10)?,
        created_at: r.get(11)?,
    })
}

/// One user's go at a piece of homework, with how its practice session stands.
#[derive(Clone, Debug)]
pub struct Work {
    pub homework_id: String,
    pub user_id: i64,
    pub session_id: String,
    pub submitted_at: i64,
    pub status: String,
    pub note: String,
    pub score: i64,
    pub total: i64,
}

impl Work {
    /// "started" (not handed in), "marking", "done" (marked) or "failed" (handed in, but could not be marked).
    fn state(&self) -> &'static str {
        match self.status.as_str() {
            "marked" => "done",
            "marking" => "marking",
            "failed" => "failed",
            _ => "started",
        }
    }
}

const W_SELECT: &str = "SELECT a.homework_id, a.user_id, a.session_id, a.submitted_at, s.status, s.error, s.score, s.total
     FROM homework_attempts a JOIN practice_sessions s ON s.id = a.session_id JOIN homework h ON h.id = a.homework_id";

fn w_row(r: &rusqlite::Row) -> rusqlite::Result<Work> {
    Ok(Work {
        homework_id: r.get(0)?,
        user_id: r.get(1)?,
        session_id: r.get(2)?,
        submitted_at: r.get(3)?,
        status: r.get(4)?,
        note: r.get(5)?,
        score: r.get(6)?,
        total: r.get(7)?,
    })
}

impl Db {
    pub async fn add_homework(&self, h: Homework) -> anyhow::Result<()> {
        self.call(move |c| {
            c.execute(
                "INSERT INTO homework (id, vault_id, set_by, title, kind, instructions, due_at, settings, question_ids, status, error, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![h.id, h.vault_id, h.set_by, h.title, h.kind, h.instructions, h.due_at, h.settings.to_string(), serde_json::to_string(&h.question_ids).unwrap_or_default(), h.status, h.error, now()],
            )
            .map(|_| ())
        })
        .await
    }

    pub async fn homework(&self, id: String) -> anyhow::Result<Option<Homework>> {
        self.call(move |c| c.query_row(&format!("SELECT {H_COLS} FROM homework WHERE id = ?1"), [id], h_row).optional()).await
    }

    /// A vault's homework, the latest set first.
    pub async fn vault_homework(&self, vault: String) -> anyhow::Result<Vec<Homework>> {
        self.call(move |c| {
            let mut st = c.prepare(&format!("SELECT {H_COLS} FROM homework WHERE vault_id = ?1 ORDER BY created_at DESC, rowid DESC"))?;
            let rows = st.query_map([vault], h_row)?.collect();
            rows
        })
        .await
    }

    async fn finish_homework(&self, id: String, status: &'static str, error: String, question_ids: Vec<i64>) -> anyhow::Result<()> {
        self.call(move |c| {
            c.execute(
                "UPDATE homework SET status = ?2, error = ?3, question_ids = ?4 WHERE id = ?1",
                params![id, status, error, serde_json::to_string(&question_ids).unwrap_or_default()],
            )
            .map(|_| ())
        })
        .await
    }

    async fn set_homework_due(&self, id: String, due_at: i64) -> anyhow::Result<()> {
        self.call(move |c| c.execute("UPDATE homework SET due_at = ?2 WHERE id = ?1", params![id, due_at]).map(|_| ())).await
    }

    /// Remove a piece of homework. Goes not yet handed in are removed too; handed-in ones stay in their owners'
    /// My Tests, with their marks.
    async fn delete_homework(&self, id: String) -> anyhow::Result<()> {
        self.call(move |c| {
            let tx = c.transaction()?;
            tx.execute(
                "DELETE FROM practice_sessions WHERE status = 'ready' AND id IN (SELECT session_id FROM homework_attempts WHERE homework_id = ?1)",
                [&id],
            )?;
            tx.execute("DELETE FROM homework WHERE id = ?1", [&id])?;
            tx.commit()
        })
        .await
    }

    /// After a restart, nothing is writing the questions any more.
    pub async fn fail_unfinished_homework(&self) -> anyhow::Result<()> {
        self.call(|c| {
            c.execute(
                "UPDATE homework SET status = 'failed', error = 'The site restarted while the questions were being written. Delete this and set it again.' WHERE status = 'generating'",
                [],
            )
            .map(|_| ())
        })
        .await
    }

    /// Every go at a vault's homework.
    async fn vault_homework_work(&self, vault: String) -> anyhow::Result<Vec<Work>> {
        self.call(move |c| {
            let mut st = c.prepare(&format!("{W_SELECT} WHERE h.vault_id = ?1"))?;
            let rows = st.query_map([vault], w_row)?.collect();
            rows
        })
        .await
    }

    /// One user's goes at homework, in every vault.
    async fn user_homework_work(&self, user: i64) -> anyhow::Result<Vec<Work>> {
        self.call(move |c| {
            let mut st = c.prepare(&format!("{W_SELECT} WHERE a.user_id = ?1"))?;
            let rows = st.query_map([user], w_row)?.collect();
            rows
        })
        .await
    }

    /// The session of a user's go at a piece of homework, making it from `session` the first time. Starting twice
    /// (two tabs, two clicks) gives the same one.
    async fn start_homework(&self, homework: String, user: i64, session: Session) -> anyhow::Result<String> {
        self.call(move |c| {
            let tx = c.transaction()?;
            let there: Option<String> = tx
                .query_row("SELECT session_id FROM homework_attempts WHERE homework_id = ?1 AND user_id = ?2", params![homework, user], |r| r.get(0))
                .optional()?;
            if let Some(id) = there {
                return Ok(id);
            }
            let t = now();
            tx.execute(
                "INSERT INTO practice_sessions (id, vault_id, user_id, title, kind, settings, status, question_ids, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'ready', ?7, ?8, ?8)",
                params![session.id, session.vault_id, user, session.title, session.kind, session.settings.to_string(), serde_json::to_string(&session.question_ids).unwrap_or_default(), t],
            )?;
            tx.execute(
                "INSERT INTO homework_attempts (homework_id, user_id, session_id, started_at) VALUES (?1, ?2, ?3, ?4)",
                params![homework, user, session.id, t],
            )?;
            tx.commit()?;
            Ok(session.id)
        })
        .await
    }

    /// Note when a homework session was handed in. Does nothing for other sessions.
    pub async fn homework_handed_in(&self, session: String) -> anyhow::Result<()> {
        self.call(move |c| c.execute("UPDATE homework_attempts SET submitted_at = ?2 WHERE session_id = ?1", params![session, now()]).map(|_| ())).await
    }
}

// ---------------------------------------------------------------- the Homework tab (what a user has been set)

#[derive(Deserialize)]
pub struct MineQuery {
    #[serde(default)]
    error: String,
}

/// The homework set in the vaults the signed-in account can open: what is still to do, soonest due first, and what
/// has been handed in. Admins are shown where to set it instead.
pub async fn my_page(State(st): State<AppState>, user: CurrentUser, Query(q): Query<MineQuery>) -> AppResult {
    let vaults = vaults_for(&st, &user).await?;
    let mut todo: Vec<HomeworkItem> = Vec::new();
    let mut done: Vec<HomeworkItem> = Vec::new();
    if !user.is_admin {
        let work: HashMap<String, Work> = st.db.user_homework_work(user.id).await?.into_iter().map(|w| (w.homework_id.clone(), w)).collect();
        let t = now();
        for v in &vaults {
            for h in st.db.vault_homework(v.id.clone()).await?.into_iter().filter(|h| h.status == "ready") {
                let w = work.get(&h.id);
                let state = w.map(Work::state).unwrap_or("not_started");
                let handed_in = !matches!(state, "not_started" | "started");
                let submitted = w.map(|w| w.submitted_at).unwrap_or(0);
                let score = match w {
                    Some(w) if state == "done" && w.total > 0 => format!("{} / {} ({}%)", w.score, w.total, (w.score * 100 + w.total / 2) / w.total),
                    _ => String::new(),
                };
                let item = HomeworkItem {
                    id: h.id,
                    vault_id: v.id.clone(),
                    vault_name: v.name.clone(),
                    title: h.title,
                    kind: kind_label(&h.kind).into(),
                    instructions: h.instructions,
                    questions: h.question_ids.len(),
                    due_at: h.due_at,
                    due: crate::templates::fmt_ts(h.due_at),
                    state: state.into(),
                    session_id: w.map(|w| w.session_id.clone()).unwrap_or_default(),
                    submitted_at: submitted,
                    submitted: if submitted > 0 { crate::templates::fmt_ts(submitted) } else { String::new() },
                    overdue: !handed_in && t > h.due_at,
                    late: handed_in && submitted > h.due_at,
                    score,
                    note: w.map(|w| w.note.clone()).unwrap_or_default(),
                };
                if handed_in {
                    done.push(item);
                } else {
                    todo.push(item);
                }
            }
        }
    }
    todo.sort_by_key(|i| i.due_at);
    done.sort_by_key(|i| std::cmp::Reverse(i.submitted_at));
    let error = match q.error.as_str() {
        "gone" => "The questions for that homework have been removed from the vault. Ask your teacher to set it again.",
        _ => "",
    };
    Ok(render(&HomeworkPage {
        page: PageCtx::for_user(&user),
        csrf: user.csrf.clone(),
        todo,
        done,
        error: error.into(),
        vaults: vaults.into_iter().map(|v| (v.id, v.name)).collect(),
    }))
}

/// Start (or go back to) a piece of homework: its practice session, opened on the Practice page.
pub async fn start(State(st): State<AppState>, user: CurrentUser, Path(hid): Path<String>, Form(f): Form<CsrfForm>) -> AppResult {
    user.check_csrf(&f.csrf)?;
    let h = st.db.homework(hid).await?.ok_or(AppError::NotFound)?;
    let v = authorize(&st, &user, &h.vault_id).await?;
    if user.is_admin {
        return Err(AppError::BadRequest("Homework is answered by standard users. Preview its questions on the Set homework page.".into()));
    }
    if h.status != "ready" {
        return Err(AppError::NotFound);
    }
    let started = st.db.user_homework_work(user.id).await?.into_iter().find(|w| w.homework_id == h.id);
    let session = match started {
        Some(w) => w.session_id,
        None => {
            let there: Vec<i64> = st.db.questions_by_id(v.id.clone(), h.question_ids.clone()).await?.iter().map(|q| q.id).collect();
            let ids: Vec<i64> = h.question_ids.iter().copied().filter(|i| there.contains(i)).collect();
            if ids.is_empty() {
                return Ok(Redirect::to("/homework?error=gone").into_response());
            }
            // topicTitle: keep the title the admin gave, rather than naming the session after its topics.
            let mut settings = json!({ "homework": h.id, "test": h.kind == "test", "topicTitle": true, "count": ids.len() });
            for k in ["topics", "resource", "difficulty", "profile"] {
                if let Some(val) = h.settings.get(k).filter(|x| !x.is_null()) {
                    settings[k] = val.clone();
                }
            }
            let kind = match h.kind.as_str() {
                "retrieval" => "retrieval",
                "past_paper" => "hub",
                _ => "generated",
            };
            let s = Session {
                id: ph::new_id(),
                vault_id: v.id.clone(),
                user_id: user.id,
                title: h.title.clone(),
                kind: kind.into(),
                settings,
                status: "ready".into(),
                error: String::new(),
                question_ids: ids,
                score: 0,
                total: 0,
                created_at: 0,
            };
            st.db.start_homework(h.id.clone(), user.id, s).await?
        }
    };
    Ok(Redirect::to(&format!("/v/{}/practice#quiz/{session}", v.id)).into_response())
}

// ---------------------------------------------------------------- setting homework (admins)

pub async fn set_page(State(st): State<AppState>, AdminUser(user): AdminUser, Path(id): Path<String>) -> AppResult {
    let v = authorize(&st, &user, &id).await?;
    let s = Settings::load(&st.db).await?;
    Ok(render(&HomeworkSetPage {
        page: PageCtx::for_user(&user),
        csrf: user.csrf.clone(),
        vault_id: v.id,
        vault_name: v.name,
        configured: s.api_key.is_some(),
    }))
}

/// The standard users a vault's homework goes to: (id, username), by name.
async fn assigned(st: &AppState, vault: &str) -> Result<Vec<(i64, String)>, ApiErr> {
    let with: HashSet<i64> = st.db.vault_access_pairs().await?.into_iter().filter(|(_, v)| v == vault).map(|(u, _)| u).collect();
    Ok(st.db.list_users().await?.into_iter().filter(|u| u.role == "member" && !u.disabled && with.contains(&u.id)).map(|u| (u.id, u.username)).collect())
}

/// Everything set in a vault, each with who has and has not handed it in and what they scored.
pub async fn list(State(st): State<AppState>, AdminUser(user): AdminUser, Path(id): Path<String>) -> ApiResult {
    let v = authorize(&st, &user, &id).await?;
    let students = assigned(&st, &v.id).await?;
    let names: HashMap<i64, String> = st.db.list_users().await?.into_iter().map(|u| (u.id, u.username)).collect();
    let work = st.db.vault_homework_work(v.id.clone()).await?;
    let t = now();
    let out: Vec<Value> = st
        .db
        .vault_homework(v.id.clone())
        .await?
        .into_iter()
        .map(|h| {
            let goes: HashMap<i64, &Work> = work.iter().filter(|w| w.homework_id == h.id).map(|w| (w.user_id, w)).collect();
            // Everyone assigned now, and anyone who had a go but is no longer assigned (their mark is kept).
            let mut people: Vec<(i64, String, bool)> = students.iter().map(|(i, n)| (*i, n.clone(), true)).collect();
            for uid in goes.keys() {
                if !students.iter().any(|(i, _)| i == uid) {
                    people.push((*uid, names.get(uid).cloned().unwrap_or_else(|| "(deleted)".into()), false));
                }
            }
            people.sort_by_key(|p| p.1.to_lowercase());
            let rows: Vec<Value> = people
                .into_iter()
                .map(|(uid, name, current)| {
                    let w = goes.get(&uid);
                    let state = w.map(|w| w.state()).unwrap_or("not_started");
                    let handed_in = !matches!(state, "not_started" | "started");
                    let submitted = w.map(|w| w.submitted_at).unwrap_or(0);
                    json!({
                        "user": name,
                        "assigned": current,
                        "state": state,
                        "score": w.filter(|_| state == "done").map(|w| w.score),
                        "total": w.filter(|_| state == "done").map(|w| w.total),
                        "submittedAt": submitted,
                        "late": handed_in && submitted > h.due_at,
                        "overdue": !handed_in && t > h.due_at,
                        "note": w.map(|w| w.note.clone()).unwrap_or_default(),
                    })
                })
                .collect();
            json!({
                "id": h.id,
                "title": h.title,
                "kind": h.kind,
                "kindLabel": kind_label(&h.kind),
                "instructions": h.instructions,
                "dueAt": h.due_at,
                "createdAt": h.created_at,
                "setBy": names.get(&h.set_by).cloned().unwrap_or_default(),
                "status": h.status,
                "error": h.error,
                "questions": h.question_ids.len(),
                "asked": h.settings.get("asked").cloned().unwrap_or(Value::Null),
                "rows": rows,
            })
        })
        .collect();
    ok(json!({ "students": students.iter().map(|s| s.1.clone()).collect::<Vec<_>>(), "homework": out }))
}

#[derive(Deserialize)]
pub struct CreateBody {
    kind: String,
    title: String,
    #[serde(default)]
    instructions: String,
    /// When it is to be handed in by (Unix seconds).
    due_at: i64,
    /// A quiz's or test's choices, as the Quiz creator makes them.
    #[serde(default)]
    quiz: Option<GenerateBody>,
    /// A retrieval task's document and number of questions.
    #[serde(default)]
    note: String,
    #[serde(default)]
    count: Option<usize>,
    /// The past paper questions chosen.
    #[serde(default)]
    question_ids: Vec<i64>,
}

fn clean_line(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max).collect::<String>().trim().to_string()
}

fn check_due(due_at: i64) -> Result<(), ApiErr> {
    let t = now();
    if due_at <= t {
        return Err(ApiErr::Bad("Choose a completion date in the future.".into()));
    }
    if due_at > t + 2 * 366 * 86_400 {
        return Err(ApiErr::Bad("Choose a completion date within the next two years.".into()));
    }
    Ok(())
}

const NO_KEY: &str = "No Anthropic API key is set. Add one under Admin → Claude settings.";

/// Set a piece of homework. Past paper questions are ready at once; questions Claude writes are ready when it has
/// written them, and only then do users see the work.
pub async fn create(State(st): State<AppState>, ClientIp(ip): ClientIp, AdminUser(user): AdminUser, Path(id): Path<String>, headers: HeaderMap, Json(b): Json<CreateBody>) -> ApiResult {
    check_csrf(&user, &headers)?;
    let v = authorize(&st, &user, &id).await?;
    if !KINDS.iter().any(|k| k.0 == b.kind) {
        return Err(ApiErr::Bad("Choose what kind of homework to set.".into()));
    }
    let title = clean_line(&b.title, 150);
    if title.is_empty() {
        return Err(ApiErr::Bad("Give the homework a title.".into()));
    }
    check_due(b.due_at)?;
    let instructions: String = b.instructions.chars().filter(|c| !c.is_control() || *c == '\n').take(2000).collect::<String>().trim().to_string();
    let has_key = Settings::load(&st.db).await?.api_key.is_some();

    // What is chosen already, what Claude still has to write, and what to keep about the choices.
    let mut ready: Vec<i64> = Vec::new();
    let mut job: Option<Generation> = None;
    let settings: Value;
    match b.kind.as_str() {
        "past_paper" => {
            let mut seen = HashSet::new();
            let wanted: Vec<i64> = b.question_ids.iter().copied().filter(|i| seen.insert(*i)).collect();
            if wanted.len() > MAX_PAPER_QUESTIONS {
                return Err(ApiErr::Bad(format!("Choose at most {MAX_PAPER_QUESTIONS} questions.")));
            }
            let found: Vec<Question> = st.db.questions_by_id(v.id.clone(), wanted.clone()).await?.into_iter().filter(|q| q.source == "paper").collect();
            ready = wanted.into_iter().filter(|i| found.iter().any(|q| q.id == *i)).collect();
            if ready.is_empty() {
                return Err(ApiErr::Bad("Choose at least one past paper question.".into()));
            }
            let mut topics: Vec<String> = Vec::new();
            for t in found.iter().flat_map(|q| q.topics.iter()) {
                if !topics.contains(t) {
                    topics.push(t.clone());
                }
            }
            settings = json!({ "topics": topics });
        }
        "retrieval" => {
            if !has_key {
                return Err(ApiErr::Bad(NO_KEY.into()));
            }
            let (topics, text) = ph::check_retrieval_note(&st, &v.id, &b.note).await?;
            let doc = b.note.rsplit('/').next().unwrap_or(&b.note).trim_end_matches(".md").to_string();
            let count = b.count.unwrap_or(8).clamp(3, 15);
            settings = json!({ "topics": topics, "resource": { "note": b.note, "title": doc }, "asked": count });
            job = Some(Generation::retrieval(topics, count, ResourceJob::new(b.note.clone(), doc, text)));
        }
        _ => {
            let quiz = b.quiz.ok_or_else(|| ApiErr::Bad("Choose what the questions are about.".into()))?;
            let c = ph::check_quiz(&st, &v.id, &quiz).await?;
            if c.needs_claude() && !has_key {
                return Err(ApiErr::Bad(NO_KEY.into()));
            }
            settings = c.summary();
            let (from_bank, rest) = c.into_homework(&st, &v.id).await?;
            ready = from_bank;
            job = rest;
        }
    }

    let hid = ph::new_id();
    st.db
        .add_homework(Homework {
            id: hid.clone(),
            vault_id: v.id.clone(),
            set_by: user.id,
            title: title.clone(),
            kind: b.kind.clone(),
            instructions,
            due_at: b.due_at,
            settings,
            question_ids: ready.clone(),
            status: if job.is_some() { "generating".into() } else { "ready".into() },
            error: String::new(),
            created_at: 0,
        })
        .await?;
    st.db.audit(user.audit_id(), Some(ip), "homework_set", format!("{}: {title} ({})", v.name, kind_label(&b.kind))).await;
    if let Some(g) = job {
        let (st2, w, vid, hid2) = (st.clone(), ph::who(&user), v.id.clone(), hid.clone());
        tokio::spawn(async move {
            // Now and then a reply holds no usable question. Nobody is waiting at the screen to try again, so try
            // once more before saying it failed.
            let mut result = ph::write_questions(&st2, &w, &vid, &g).await;
            if let Err(e) = &result {
                tracing::warn!("writing homework questions failed, trying again: {e}");
                result = ph::write_questions(&st2, &w, &vid, &g).await;
            }
            let done = match result {
                Ok(written) => {
                    let mut all: Vec<i64> = ready.into_iter().chain(written).collect();
                    {
                        use rand::seq::SliceRandom;
                        all.shuffle(&mut rand::thread_rng());
                    }
                    st2.db.finish_homework(hid2, "ready", String::new(), all).await
                }
                // Users must not be given less than the admin asked for without the admin knowing.
                Err(e) => st2.db.finish_homework(hid2, "failed", e, Vec::new()).await,
            };
            if let Err(e) = done {
                tracing::error!("saving homework: {e:#}");
            }
        });
    }
    ok(json!({ "id": hid }))
}

async fn vault_item(st: &AppState, vault: &str, hid: String) -> Result<Homework, ApiErr> {
    st.db.homework(hid).await?.filter(|h| h.vault_id == vault).ok_or(ApiErr::NotFound)
}

/// The questions of a piece of homework with their answers and mark schemes, for the admin to look over.
pub async fn preview(State(st): State<AppState>, AdminUser(user): AdminUser, Path((id, hid)): Path<(String, String)>) -> ApiResult {
    let v = authorize(&st, &user, &id).await?;
    let h = vault_item(&st, &v.id, hid).await?;
    let found = st.db.questions_by_id(v.id.clone(), h.question_ids.clone()).await?;
    let idx = index_for(&st, &v.id).await?;
    let vid = v.id.clone();
    let list = tokio::task::spawn_blocking(move || {
        h.question_ids.iter().filter_map(|i| found.iter().find(|q| q.id == *i)).map(|q| ph::question_json(&idx, &vid, q, true)).collect::<Vec<_>>()
    })
    .await?;
    ok(json!({ "questions": list }))
}

#[derive(Deserialize)]
pub struct DueBody {
    due_at: i64,
}

/// Move the completion date.
pub async fn set_due(State(st): State<AppState>, AdminUser(user): AdminUser, Path((id, hid)): Path<(String, String)>, headers: HeaderMap, Json(b): Json<DueBody>) -> ApiResult {
    check_csrf(&user, &headers)?;
    let v = authorize(&st, &user, &id).await?;
    let h = vault_item(&st, &v.id, hid).await?;
    check_due(b.due_at)?;
    st.db.set_homework_due(h.id, b.due_at).await?;
    ok(json!({ "ok": true }))
}

pub async fn remove(State(st): State<AppState>, ClientIp(ip): ClientIp, AdminUser(user): AdminUser, Path((id, hid)): Path<(String, String)>, headers: HeaderMap) -> ApiResult {
    check_csrf(&user, &headers)?;
    let v = authorize(&st, &user, &id).await?;
    let h = vault_item(&st, &v.id, hid).await?;
    st.db.delete_homework(h.id).await?;
    st.db.audit(user.audit_id(), Some(ip), "homework_deleted", format!("{}: {}", v.name, h.title)).await;
    ok(json!({ "ok": true }))
}

/// Homework details shown with a user's homework session.
pub async fn for_session(st: &AppState, s: &Session) -> Result<Option<Value>, ApiErr> {
    let Some(hid) = s.settings.get("homework").and_then(Value::as_str) else { return Ok(None) };
    Ok(st
        .db
        .homework(hid.to_string())
        .await?
        .map(|h| json!({ "title": h.title, "kindLabel": kind_label(&h.kind), "test": h.kind == "test", "dueAt": h.due_at, "instructions": h.instructions })))
}
