//! The exam coach: one chatbot that teaches the course from the student's notes and coaches them on their results.
//! It is not sent everything up front. It looks up what it needs with tools (searching and reading notes, the
//! student's results and answers, past paper questions, paper guides and exam board documents) and can set work.

use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    handlers::{
        ingest::Settings,
        practice::{self as ph, DeckBody, GenerateBody, ReportBody, MIND_MAP_KIND, REPORT_KINDS},
    },
    practice::{self, paper_label, Question, Who, DIFFICULTIES, MAX_MARKS, MAX_QUESTIONS, TYPES},
    search::plain_text,
    vault::{self, VaultIndex},
    AppState,
};

/// Rounds of tool calls in one reply before the coach is told to answer from what it has.
const MAX_TOOL_ROUNDS: usize = 8;
/// Room for each turn's thinking and reply.
const MAX_TOKENS: u64 = 32_000;
/// Characters of a note given in one read.
const NOTE_PART: usize = 30_000;
/// Notes a search gives back.
const SEARCH_HITS: usize = 8;
/// Pieces of work the coach may set in one reply.
const MAX_SET: usize = 4;

/// What the coach works with while it answers one message.
pub struct Coach {
    pub st: AppState,
    pub who: Who,
    pub vault_id: String,
    pub idx: Arc<VaultIndex>,
    pub settings: Settings,
    /// The vault's topics (its topic pages).
    pub topics: Vec<String>,
    /// The topics with documents to do a retrieval quiz with.
    pub quiz_topics: Vec<String>,
    /// The titles of the work set in this reply.
    pub set: Vec<String>,
    /// What was looked up and set for this reply, as the page shows it.
    pub steps: Vec<String>,
}

/// The tools, in a fixed order (the list is part of the cached prompt).
fn tools() -> Value {
    let obj = |props: Value, required: &[&str]| json!({ "type": "object", "properties": props, "required": required, "additionalProperties": false });
    let type_ids: Vec<&str> = TYPES.iter().map(|t| t.0).collect();
    let type_help = format!("How the questions are answered: {}", TYPES.iter().map(|t| format!("{} ({})", t.0, t.1.to_lowercase())).collect::<Vec<_>>().join(", "));
    let report_ids: Vec<&str> = REPORT_KINDS.iter().map(|k| k.0).collect();
    let report_help = format!("What to write: {}", REPORT_KINDS.iter().map(|k| format!("{} ({})", k.0, k.2.to_lowercase())).collect::<Vec<_>>().join("; "));
    json!([
        {
            "name": "search_notes",
            "description": "Search the student's revision notes (every note in their vault, including notes made from their slides and documents) for words or phrases. Gives the best-matching notes, most relevant first, with the lines that match. Use several key words at once; put an exact phrase in double quotes. Then read the notes you need with read_note.",
            "input_schema": obj(json!({
                "query": { "type": "string", "description": "Words to look for, such as: RAID mirroring striping" },
                "topic": { "type": "string", "description": "Only notes on this topic (one of the course's topic names). Leave out to search everything." }
            }), &["query"]),
        },
        {
            "name": "read_note",
            "description": "Read one note. Long notes come in parts: the end of each part says where the next starts. Give the note's path as search_notes or list_topic_notes show it, or its name.",
            "input_schema": obj(json!({
                "note": { "type": "string", "description": "The note's path or name" },
                "start": { "type": "integer", "description": "Where to start reading, for the next part of a long note (default 0)" }
            }), &["note"]),
        },
        {
            "name": "list_topic_notes",
            "description": "The notes on one topic (every note linking to its topic page), with the topic page's own summary.",
            "input_schema": obj(json!({ "topic": { "type": "string", "description": "One of the course's topic names" } }), &["topic"]),
        },
        {
            "name": "get_my_results",
            "description": "The student's practice results, worked out by the site: overall, and by topic, specification area, question type and mark level; flashcard results; the red, amber and green grades last given to each topic; and the work set for them (retrieval quizzes) with whether it is done.",
            "input_schema": obj(json!({}), &[]),
        },
        {
            "name": "get_my_answers",
            "description": "The student's own marked answers, newest first: the question, what they wrote, the marks and the marker's feedback.",
            "input_schema": obj(json!({
                "topic": { "type": "string", "description": "Only answers to questions on this topic" },
                "lost_marks_only": { "type": "boolean", "description": "Only answers that lost marks" },
                "limit": { "type": "integer", "description": "How many (1 to 25, default 10)" }
            }), &[]),
        },
        {
            "name": "search_past_questions",
            "description": "Search the bank of real past paper questions, with their mark schemes. Filter by words, topic, paper number and marks. Each question's id is given, for set_past_paper_questions.",
            "input_schema": obj(json!({
                "query": { "type": "string", "description": "Words in the question or its mark scheme" },
                "topic": { "type": "string", "description": "One of the course's topic names" },
                "paper": { "type": "string", "description": "A paper number, such as: Paper 1" },
                "marks": { "type": "integer", "description": "Only questions worth this many marks" },
                "limit": { "type": "integer", "description": "How many (1 to 10, default 5)" }
            }), &[]),
        },
        {
            "name": "read_paper_guide",
            "description": "Guides to the exam papers: the areas each paper examines, its question styles, command words, how marks are earned, and the common mistakes examiners report.",
            "input_schema": obj(json!({ "paper": { "type": "string", "description": "A paper, such as: Paper 1. Leave out for every paper." } }), &[]),
        },
        {
            "name": "read_exam_board_documents",
            "description": "What was read from the exam board's documents uploaded for this course (the specification, examiners' reports, answers and commentaries, notes and guidance), and the examiners' notes on each exam year.",
            "input_schema": obj(json!({
                "kind": { "type": "string", "enum": ["specification", "examiner_report", "answers_commentary", "notes_guidance", "mark_scheme", "year_notes"], "description": "Only one kind of document" },
                "year": { "type": "integer", "description": "Only documents about this exam year" }
            }), &[]),
        },
        {
            "name": "set_retrieval_quiz",
            "description": "Set a retrieval quiz: the student opens one of their documents on a topic, finds the answers in it, then takes a short quiz without it. Give a document (its path from search_notes or list_topic_notes) to choose it for them; without one they choose a document on the topic.",
            "input_schema": obj(json!({
                "topic": { "type": "string", "description": "The topic's exact name" },
                "note": { "type": "string", "description": "The document to quiz on: its path" },
                "count": { "type": "integer", "description": "Questions with the document open (3 to 15, default 8)" },
                "reason": { "type": "string", "description": "Why, in a sentence the student will see" }
            }), &["topic", "reason"]),
        },
        {
            "name": "set_quiz",
            "description": "Set a quiz of exam-style questions with every choice made for the student, as the Quiz creator would: Claude writes the questions from their notes (source claude), or they come from the past paper question bank (bank), or half and half (mix). Give a paper to write the questions in that paper's style, on some of its specification areas.",
            "input_schema": obj(json!({
                "topics": { "type": "array", "items": { "type": "string" }, "description": "Topic names, exactly as the course has them" },
                "types": { "type": "array", "items": { "type": "string", "enum": type_ids }, "description": type_help },
                "marks": { "type": "array", "items": { "type": "integer" }, "description": format!("Mark levels to write questions at (1 to {MAX_MARKS})") },
                "difficulty": { "type": "string", "enum": DIFFICULTIES },
                "count": { "type": "integer", "description": format!("How many questions (1 to {MAX_QUESTIONS})") },
                "source": { "type": "string", "enum": ["claude", "bank", "mix"], "description": "Where the questions come from (default claude)" },
                "paper": { "type": "string", "description": "A paper, such as: Paper 1 (it must have a paper guide)" },
                "spec": { "type": "array", "items": { "type": "string" }, "description": "With a paper: its specification areas to cover, as the paper guide names them" },
                "focus": { "type": "string", "description": "What the questions should focus on, in a sentence or two" },
                "reason": { "type": "string", "description": "Why, in a sentence the student will see" }
            }), &["topics", "types", "marks", "difficulty", "count", "reason"]),
        },
        {
            "name": "set_past_paper_questions",
            "description": "Set chosen past paper questions to answer, by their ids from search_past_questions.",
            "input_schema": obj(json!({
                "question_ids": { "type": "array", "items": { "type": "integer" }, "description": "The questions' ids (at most 50)" },
                "title": { "type": "string", "description": "A short name for the set, such as: Paper 1 networking questions" },
                "reason": { "type": "string", "description": "Why, in a sentence the student will see" }
            }), &["question_ids", "reason"]),
        },
        {
            "name": "set_flashcards",
            "description": "Set a deck of flashcards for the student to learn, written from their notes on the topics given. It is done when they have reviewed every card.",
            "input_schema": obj(json!({
                "topics": { "type": "array", "items": { "type": "string" }, "description": "Topic names, exactly as the course has them" },
                "difficulty": { "type": "string", "enum": DIFFICULTIES },
                "count": { "type": "integer", "description": "How many cards (1 to 60)" },
                "focus": { "type": "string", "description": "What the cards should focus on, such as key terms or comparisons" },
                "reason": { "type": "string", "description": "Why, in a sentence the student will see" }
            }), &["topics", "difficulty", "count", "reason"]),
        },
        {
            "name": "set_study_guide",
            "description": "Set a study guide or other written revision material, written from the student's notes on the topics given. It is done when they have read it.",
            "input_schema": obj(json!({
                "kind": { "type": "string", "enum": report_ids, "description": report_help },
                "topics": { "type": "array", "items": { "type": "string" }, "description": "Topic names, exactly as the course has them" },
                "focus": { "type": "string", "description": "What to focus on; for custom, what to write (structure, style and length)" },
                "reason": { "type": "string", "description": "Why, in a sentence the student will see" }
            }), &["kind", "topics", "reason"]),
        },
        {
            "name": "set_mind_map",
            "description": "Set a mind map of the student's notes on the topics given: their main themes and how the ideas branch out. It is done when they have opened it.",
            "input_schema": obj(json!({
                "topics": { "type": "array", "items": { "type": "string" }, "description": "Topic names, exactly as the course has them" },
                "focus": { "type": "string", "description": "What the map should focus on" },
                "reason": { "type": "string", "description": "Why, in a sentence the student will see" }
            }), &["topics", "reason"]),
        },
    ])
}

/// The system prompt: the admin's persona, how the tools are used, and what this course has.
pub fn system(persona: &str, context: String) -> Vec<Value> {
    vec![
        json!({ "type": "text", "text": persona }),
        json!({ "type": "text", "text": crate::prompts::COACH_TOOLS }),
        json!({ "type": "text", "text": context, "cache_control": { "type": "ephemeral" } }),
    ]
}

impl Coach {
    /// Answer the conversation's last message. Text is sent to `events` as `{"delta": text}` while it is written,
    /// and each look-up as `{"status": what}`. Returns the reply to save.
    pub async fn reply(&mut self, system: Vec<Value>, mut messages: Vec<Value>, events: &UnboundedSender<Value>) -> Result<String, String> {
        let tools = tools();
        let mut texts: Vec<String> = Vec::new();
        let mut rounds = 0usize;
        loop {
            // The reply's text is passed on as it comes; text after a look-up starts a new paragraph.
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let (ev, gap) = (events.clone(), !texts.is_empty());
            let forward = tokio::spawn(async move {
                let mut first = true;
                while let Some(t) = rx.recv().await {
                    if first && gap {
                        let _ = ev.send(json!({ "delta": "\n\n" }));
                    }
                    first = false;
                    let _ = ev.send(json!({ "delta": t }));
                }
            });
            let r = practice::ask_turn(&self.st, &self.who, &self.vault_id, "exam coach", &system, &messages, &tools, MAX_TOKENS, tx).await;
            let _ = forward.await;
            let reply = r?;
            let content: Vec<Value> = reply.get("content").and_then(Value::as_array).cloned().unwrap_or_default();
            let text: String = content.iter().filter(|b| kind(b) == "text").filter_map(|b| b.get("text").and_then(Value::as_str)).collect();
            if !text.trim().is_empty() {
                texts.push(text.trim().to_string());
            }
            match reply.get("stop_reason").and_then(Value::as_str) {
                Some("tool_use") => {}
                Some("refusal") => return Err("Claude declined this request.".into()),
                Some("max_tokens") => return Err("The coach's reply was too long and was cut off. Try asking for less at once.".into()),
                _ => break,
            }
            let calls: Vec<Value> = content.iter().filter(|b| kind(b) == "tool_use").cloned().collect();
            if calls.is_empty() || rounds > MAX_TOOL_ROUNDS {
                break;
            }
            rounds += 1;
            let mut results = Vec::new();
            for call in &calls {
                let id = call.get("id").and_then(Value::as_str).unwrap_or("");
                let name = call.get("name").and_then(Value::as_str).unwrap_or("");
                let input = call.get("input").cloned().unwrap_or(json!({}));
                let (out, is_error) = if rounds > MAX_TOOL_ROUNDS {
                    ("You have used all your look-ups for this reply. Answer now from what you have found.".to_string(), true)
                } else {
                    let what = self.describe(name, &input);
                    let _ = events.send(json!({ "status": what }));
                    self.steps.push(what);
                    match self.run(name, &input).await {
                        Ok(out) => (out, false),
                        Err(e) => (e, true),
                    }
                };
                results.push(json!({ "type": "tool_result", "tool_use_id": id, "content": out, "is_error": is_error }));
            }
            // The reply goes back exactly as it came (thinking included), then every result in one message.
            messages.push(json!({ "role": "assistant", "content": content }));
            messages.push(json!({ "role": "user", "content": results }));
        }
        let out = texts.join("\n\n");
        if out.trim().is_empty() {
            return Err("The coach's reply was empty. Try again.".into());
        }
        Ok(out)
    }

    /// What a look-up is, for the page to show while the coach works.
    fn describe(&self, name: &str, input: &Value) -> String {
        let s = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
        match name {
            "search_notes" => format!("Searching your notes for “{}”", s("query")),
            "read_note" => format!("Reading “{}”", note_title(&s("note"))),
            "list_topic_notes" => format!("Looking at your notes on {}", s("topic")),
            "get_my_results" => "Checking your results".into(),
            "get_my_answers" => if s("topic").is_empty() { "Looking at your marked answers".into() } else { format!("Looking at your marked answers on {}", s("topic")) },
            "search_past_questions" => {
                let q = s("query");
                if q.is_empty() { "Searching past paper questions".into() } else { format!("Searching past paper questions for “{q}”") }
            }
            "read_paper_guide" => "Reading the paper guide".into(),
            "read_exam_board_documents" => "Reading the exam board's documents".into(),
            "set_retrieval_quiz" => format!("Setting a retrieval quiz on {}", s("topic")),
            "set_quiz" => "Setting you a quiz".into(),
            "set_past_paper_questions" => "Setting you past paper questions".into(),
            "set_flashcards" => "Setting you flashcards".into(),
            "set_study_guide" => "Setting you a study guide".into(),
            "set_mind_map" => "Setting you a mind map".into(),
            _ => "Looking something up".into(),
        }
    }

    /// Run one tool. Errors are sentences for Claude, given back as an error result.
    async fn run(&mut self, name: &str, input: &Value) -> Result<String, String> {
        let s = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let n = |k: &str| input.get(k).and_then(Value::as_i64);
        let db_err = |_| "That could not be read just now.".to_string();
        match name {
            "search_notes" => {
                let (idx, set, topics, q, topic) = (self.idx.clone(), self.settings.clone(), self.topics.clone(), s("query"), s("topic"));
                tokio::task::spawn_blocking(move || search_notes(&idx, &set, &topics, &q, &topic)).await.map_err(|_| "The search failed.".to_string())?
            }
            "read_note" => {
                let (idx, set, note, start) = (self.idx.clone(), self.settings.clone(), s("note"), n("start").unwrap_or(0).max(0) as usize);
                tokio::task::spawn_blocking(move || read_note(&idx, &set, &note, start)).await.map_err(|_| "The note could not be read.".to_string())?
            }
            "list_topic_notes" => {
                let (idx, set, topics, topic) = (self.idx.clone(), self.settings.clone(), self.topics.clone(), s("topic"));
                tokio::task::spawn_blocking(move || list_topic_notes(&idx, &set, &topics, &topic)).await.map_err(|_| "The topic could not be read.".to_string())?
            }
            "get_my_results" => {
                let stats = practice::stats(&self.st, self.who.0, &self.vault_id).await.map_err(db_err)?;
                let grades = self.st.db.coach_grades(self.who.0, self.vault_id.clone()).await.map_err(db_err)?;
                let tasks = self.st.db.coach_tasks(self.who.0, self.vault_id.clone()).await.map_err(db_err)?;
                let work: Vec<Value> = tasks.iter().map(|t| json!({ "topic": t.topic, "kind": t.kind, "status": t.status, "reason": t.reason })).collect();
                Ok(format!(
                    "Results (percentages are of the marks available):\n{}\n\nRed/amber/green grades last given to each topic:\n{}\n\nWork set:\n{}",
                    serde_json::to_string_pretty(&stats).unwrap_or_default(),
                    grades.map(|g| serde_json::to_string_pretty(&g.0).unwrap_or_default()).unwrap_or_else(|| "(not graded yet)".into()),
                    if work.is_empty() { "(none)".to_string() } else { serde_json::to_string_pretty(&work).unwrap_or_default() }
                ))
            }
            "get_my_answers" => {
                let attempts = self.st.db.marked_attempts(self.who.0, self.vault_id.clone()).await.map_err(db_err)?;
                let topic = s("topic").to_lowercase();
                let lost = input.get("lost_marks_only").and_then(Value::as_bool).unwrap_or(false);
                let limit = n("limit").unwrap_or(10).clamp(1, 25) as usize;
                let mut out = String::new();
                let mut shown = 0;
                for a in attempts.iter().rev() {
                    let q = Question::from_snapshot(&a.question);
                    if !topic.is_empty() && !q.topics.iter().any(|t| t.to_lowercase() == topic) {
                        continue;
                    }
                    if lost && a.marks.unwrap_or(0) >= a.total {
                        continue;
                    }
                    out.push_str(&answer_text(&q, a));
                    shown += 1;
                    if shown >= limit {
                        break;
                    }
                }
                Ok(if shown == 0 { "No marked answers match.".into() } else { format!("{shown} marked answers, newest first:\n\n{out}") })
            }
            "search_past_questions" => {
                let qs = self.st.db.questions(self.vault_id.clone()).await.map_err(db_err)?;
                Ok(search_questions(&qs, &s("query"), &s("topic"), &s("paper"), n("marks"), n("limit").unwrap_or(5).clamp(1, 10) as usize))
            }
            "read_paper_guide" => {
                let profiles = self.st.db.profiles(self.vault_id.clone()).await.map_err(db_err)?;
                let want = paper_wanted(&s("paper"));
                let text: Vec<String> = profiles
                    .iter()
                    .filter(|p| want.is_empty() || format!("{} {}", p.paper_number, p.title).to_lowercase().contains(&want))
                    .map(|p| p.markdown())
                    .collect();
                Ok(if text.is_empty() { "No paper guide matches. Leave out the paper to see every guide.".into() } else { practice::cut(&text.join("\n"), 60_000) })
            }
            "read_exam_board_documents" => {
                let docs = self.st.db.docs(self.vault_id.clone()).await.map_err(db_err)?;
                let years = self.st.db.year_notes(self.vault_id.clone()).await.map_err(db_err)?;
                let (want, year) = (s("kind"), n("year"));
                let mut out = String::new();
                for d in docs.iter().filter(|d| (want.is_empty() || d.kind == want) && year.is_none_or(|y| d.info.year == y)) {
                    let label = practice::DOC_KINDS.iter().find(|k| k.0 == d.kind).map(|k| k.1).unwrap_or("Document");
                    let about = [d.info.qualification.as_str(), d.info.paper_number.as_str(), d.info.month.as_str()].iter().filter(|x| !x.is_empty()).copied().collect::<Vec<_>>().join(" ");
                    let when = if d.info.year > 0 { format!(" {}", d.info.year) } else { String::new() };
                    out.push_str(&format!("### {label}: {} ({about}{when})\n{}\n\n", d.title, practice::cut(&serde_json::to_string_pretty(&d.digest).unwrap_or_default(), 12_000)));
                }
                if want.is_empty() || want == "year_notes" {
                    for y in years.iter().filter(|y| year.is_none_or(|w| y.year == w)) {
                        out.push_str(&format!("### Examiners' notes on {} ({})\n{}\n\n", y.year, y.qualification, practice::cut(&serde_json::to_string_pretty(&y.notes).unwrap_or_default(), 12_000)));
                    }
                }
                Ok(if out.is_empty() { "No exam board documents match.".into() } else { practice::cut(&out, 60_000) })
            }
            "set_retrieval_quiz" => {
                let wanted = s("topic");
                let Some(topic) = self.quiz_topics.iter().find(|t| t.eq_ignore_ascii_case(&wanted)).cloned() else {
                    return Err(format!("“{wanted}” is not a topic with documents to quiz on. Those topics are: {}.", self.quiz_topics.join("; ")));
                };
                let mut params = json!({});
                let mut title = format!("Retrieval quiz on {topic}");
                let note = s("note");
                if !note.is_empty() {
                    let (idx, set) = (self.idx.clone(), self.settings.clone());
                    let path = tokio::task::spawn_blocking(move || note_path(&idx, &set, &note)).await.map_err(|_| "The document could not be found.".to_string())??;
                    ph::check_retrieval_note(&self.st, &self.vault_id, &path).await.map_err(ph::err_text)?;
                    title = format!("Retrieval quiz on {}", note_title(&path));
                    params["note"] = json!(path);
                }
                if let Some(c) = n("count") {
                    params["count"] = json!(c.clamp(3, 15));
                }
                self.add("retrieval", topic, title, s("reason"), params).await
            }
            "set_quiz" => {
                let mut b = GenerateBody {
                    topics: strings(input, "topics"),
                    types: strings(input, "types"),
                    marks: input.get("marks").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default(),
                    difficulty: s("difficulty"),
                    count: n("count").unwrap_or(0).max(0) as usize,
                    spec: strings(input, "spec"),
                    focus: s("focus"),
                    source: if s("source").is_empty() { "claude".into() } else { s("source") },
                    ..Default::default()
                };
                let paper = paper_wanted(&s("paper"));
                if !paper.is_empty() {
                    let profiles = self.st.db.profiles(self.vault_id.clone()).await.map_err(db_err)?;
                    let Some(p) = profiles.iter().find(|p| p.paper_number.to_lowercase() == paper || p.title.to_lowercase().contains(&paper)) else {
                        return Err(format!("There is no paper guide for “{}”. Leave out the paper, or use one of: {}.", s("paper"), profiles.iter().map(|p| p.title.clone()).collect::<Vec<_>>().join("; ")));
                    };
                    b.profile = Some(p.id);
                }
                let c = ph::check_quiz(&self.st, &self.vault_id, &b).await.map_err(ph::err_text)?;
                if b.source != "claude" && ph::bank_count(&self.st, self.who.0, &self.vault_id, &c).await.map_err(ph::err_text)? == 0 {
                    return Err("No past paper questions in the bank (that the student has not answered) match these choices. Widen them, or use source claude.".into());
                }
                let what = ph::summary_title(b.count, "question", &b.topics).replacen(" · ", " on ", 1);
                let title = format!("Quiz: {what}{}", match b.source.as_str() { "bank" => " (past papers)", "mix" => " (mixed)", _ => "" });
                let topic = b.topics.join("; ");
                self.add("quiz", topic, title, s("reason"), serde_json::to_value(&b).unwrap_or(json!({}))).await
            }
            "set_past_paper_questions" => {
                let ids: Vec<i64> = input.get("question_ids").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_i64).take(50).collect()).unwrap_or_default();
                let qs: Vec<Question> = self.st.db.questions_by_id(self.vault_id.clone(), ids).await.map_err(db_err)?.into_iter().filter(|q| q.source == "paper").collect();
                if qs.is_empty() {
                    return Err("None of those ids is a past paper question. Use the ids search_past_questions gives.".into());
                }
                let mut topics: Vec<String> = Vec::new();
                for t in qs.iter().flat_map(|q| q.topics.iter()) {
                    if !topics.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                        topics.push(t.clone());
                    }
                }
                let given: String = s("title").chars().take(120).collect();
                let title = if given.is_empty() { format!("Past papers: {}", ph::summary_title(qs.len(), "question", &topics).replacen(" · ", " on ", 1)) } else { given };
                let ids: Vec<i64> = qs.iter().map(|q| q.id).collect();
                self.add("past_papers", topics.join("; "), title.clone(), s("reason"), json!({ "questions": ids, "title": title })).await
            }
            "set_flashcards" => {
                let b = DeckBody { topics: strings(input, "topics"), difficulty: s("difficulty"), count: n("count").unwrap_or(0).max(0) as usize, focus: s("focus") };
                let (topics, _, count, _) = ph::check_deck(&self.st, &self.vault_id, &b).await.map_err(ph::err_text)?;
                let title = format!("Flashcards: {}", ph::summary_title(count, "card", &topics).replacen(" · ", " on ", 1));
                self.add("flashcards", topics.join("; "), title, s("reason"), serde_json::to_value(&b).unwrap_or(json!({}))).await
            }
            "set_study_guide" | "set_mind_map" => {
                let kind = if name == "set_mind_map" { MIND_MAP_KIND.0.to_string() } else { s("kind") };
                let b = ReportBody { kind, topics: strings(input, "topics"), focus: s("focus") };
                let (kind_id, topics, _) = ph::check_report(&self.st, &self.vault_id, &b).await.map_err(ph::err_text)?;
                let label = REPORT_KINDS.iter().chain(std::iter::once(&MIND_MAP_KIND)).find(|k| k.0 == kind_id).map(|k| k.1).unwrap_or("Study guide");
                let on = ph::summary_title(0, "", &topics);
                let title = format!("{label}: {}", on.split(" · ").nth(1).unwrap_or("all notes"));
                let task_kind = if kind_id == MIND_MAP_KIND.0 { "mind_map" } else { "study_guide" };
                self.add(task_kind, topics.join("; "), title, s("reason"), serde_json::to_value(&b).unwrap_or(json!({}))).await
            }
            _ => Err(format!("There is no tool called {name}.")),
        }
    }
}

impl Coach {
    /// Add a piece of work to the student's list, at most MAX_SET in one reply.
    async fn add(&mut self, kind: &'static str, topic: String, title: String, reason: String, params: Value) -> Result<String, String> {
        if self.set.len() >= MAX_SET {
            return Err(format!("You have already set {MAX_SET} pieces of work in this reply."));
        }
        let reason: String = reason.chars().take(300).collect();
        let reason = if reason.trim().is_empty() { "Set by your coach in a conversation.".to_string() } else { reason };
        match self.st.db.add_task(self.who.0, self.vault_id.clone(), kind, topic, title.clone(), reason, params).await {
            Ok(Some(_)) => {
                self.set.push(title.clone());
                Ok(format!("“{title}” is now on the student's list of work. It is made, with these settings, when they start it."))
            }
            Ok(None) => Ok(format!("“{title}” was already set and not yet done.")),
            Err(_) => Err("The work could not be saved just now.".into()),
        }
    }
}

/// A list of strings from a tool's input.
fn strings(input: &Value, k: &str) -> Vec<String> {
    input.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()).unwrap_or_default()
}

/// A note's path from its path or name, if it is one the coach may read.
fn note_path(idx: &VaultIndex, s: &Settings, wanted: &str) -> Result<String, String> {
    let w = wanted.trim().trim_start_matches("[[").trim_end_matches("]]");
    let w = w.split('|').next().unwrap_or(w).trim().trim_start_matches('/');
    let path = if idx.contains(w) {
        Some(w.to_string())
    } else if idx.contains(&format!("{w}.md")) {
        Some(format!("{w}.md"))
    } else {
        idx.resolve(w.trim_end_matches(".md")).map(str::to_string)
    };
    path.filter(|p| vault::is_note(p) && !left_out(s, p)).ok_or_else(|| format!("There is no note “{wanted}”. Use the path search_notes gives."))
}

fn kind(b: &Value) -> &str {
    b.get("type").and_then(Value::as_str).unwrap_or("")
}

/// A note's name from its path or link: "Unit 1/Lesson 3.md" is "Lesson 3".
fn note_title(note: &str) -> String {
    let n = note.trim().trim_start_matches("[[").trim_end_matches("]]");
    let n = n.split('|').next().unwrap_or(n);
    n.rsplit('/').next().unwrap_or(n).trim_end_matches(".md").to_string()
}

/// Notes the coach does not search or read: original files, pictures and hidden folders.
fn left_out(s: &Settings, p: &str) -> bool {
    let attachments = s.attachments.split('/').next().unwrap_or("");
    p.starts_with(&format!("{}/", s.originals)) || (!attachments.is_empty() && p.starts_with(&format!("{attachments}/"))) || p.split('/').any(|seg| seg.starts_with('.'))
}

/// The topic page's path for a topic name, and the name as the vault has it.
fn topic_page(s: &Settings, topics: &[String], wanted: &str) -> Option<(String, String)> {
    let t = topics.iter().find(|t| t.eq_ignore_ascii_case(wanted.trim()))?;
    Some((format!("{}/{t}.md", s.topics.trim_end_matches('/')), t.clone()))
}

const STOP_WORDS: &[&str] = &[
    "is", "it", "of", "to", "in", "on", "at", "an", "as", "be", "by", "do", "if", "or", "so", "up", "we", "me", "my", "no", "the", "and", "for", "are", "but", "not", "you", "all", "any", "can", "had", "her", "was", "one", "our", "out", "has", "his", "how", "its",
    "may", "who", "did", "get", "use", "what", "when", "why", "with", "this", "that", "from", "they", "them", "then", "than", "into", "about",
    "which", "their", "there", "these", "those", "does", "have", "will", "would", "should", "could", "also", "more", "most", "some", "such", "each",
    "explain", "describe", "give",
];

/// The terms of a search: phrases in double quotes kept whole, other words on their own (short and common words
/// left out), lower case.
fn terms(q: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (i, part) in q.split('"').enumerate() {
        if i % 2 == 1 {
            let p = part.trim().to_lowercase();
            if !p.is_empty() {
                out.push(p);
            }
            continue;
        }
        for w in part.split(|c: char| !(c.is_alphanumeric() || c == '-' || c == '\'' || c == '.')) {
            let w = w.trim_matches(|c: char| c == '-' || c == '\'' || c == '.').to_lowercase();
            if w.chars().count() >= 2 && !STOP_WORDS.contains(&w.as_str()) && !out.contains(&w) {
                out.push(w);
            }
        }
    }
    out.truncate(12);
    out
}

/// The notes that best match a search: each term counts by how often it is found and how rare it is across the
/// notes; a term in the note's name counts extra, and notes with more of the terms come first.
fn search_notes(idx: &VaultIndex, s: &Settings, topics: &[String], query: &str, topic: &str) -> Result<String, String> {
    let ts = terms(query);
    if ts.is_empty() {
        return Err("Give some words to search for.".into());
    }
    let candidates: Vec<String> = if topic.is_empty() {
        idx.notes().filter(|p| !left_out(s, p)).cloned().collect()
    } else {
        let Some((page, _)) = topic_page(s, topics, topic) else {
            return Err(format!("“{topic}” is not one of the topics. The topics are: {}.", topics.join("; ")));
        };
        let links = idx.links();
        let mut v: Vec<String> = links.backlinks.get(&page).map(|v| v.iter().filter(|p| !left_out(s, p)).cloned().collect()).unwrap_or_default();
        v.push(page);
        v
    };
    // How often each term is in each note, and in how many notes.
    let mut rows: Vec<(String, String, Vec<usize>)> = Vec::new();
    let mut df = vec![0usize; ts.len()];
    for p in &candidates {
        let text = practice::note_text(idx, p).to_lowercase();
        let title = note_title(p).to_lowercase();
        let counts: Vec<usize> = ts.iter().map(|t| text.matches(t.as_str()).take(50).count() + if title.contains(t.as_str()) { 1 } else { 0 }).collect();
        if counts.iter().all(|c| *c == 0) {
            continue;
        }
        for (i, c) in counts.iter().enumerate() {
            if *c > 0 {
                df[i] += 1;
            }
        }
        rows.push((p.clone(), title, counts));
    }
    if rows.is_empty() {
        return Ok(format!("No notes contain any of: {}. Try other words.", ts.join(", ")));
    }
    let total = candidates.len().max(1) as f64;
    let mut scored: Vec<(f64, &(String, String, Vec<usize>))> = rows
        .iter()
        .map(|r| {
            let mut score = 0.0;
            let mut found = 0;
            for (i, c) in r.2.iter().enumerate() {
                if *c == 0 {
                    continue;
                }
                found += 1;
                let idf = (1.0 + total / df[i] as f64).ln();
                score += idf * (1.0 + (*c as f64).ln());
                if r.1.contains(ts[i].as_str()) {
                    score += 2.0 * idf;
                }
            }
            (score * (0.4 + 0.6 * found as f64 / ts.len() as f64), r)
        })
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.1 .0.cmp(&b.1 .0)));
    let mut out = format!("{} notes match; the {} best:\n\n", rows.len(), scored.len().min(SEARCH_HITS));
    for (_, (path, _, _)) in scored.iter().take(SEARCH_HITS) {
        out.push_str(&format!("## {}\npath: {path}\n", note_title(path)));
        let text = practice::note_text(idx, path);
        let mut lines: Vec<(usize, &str)> = text
            .lines()
            .map(|l| (ts.iter().filter(|t| l.to_lowercase().contains(t.as_str())).count(), l))
            .filter(|(n, l)| *n > 0 && !l.trim().is_empty())
            .collect();
        lines.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, l) in lines.iter().take(3) {
            let plain = plain_text(l);
            if !plain.is_empty() {
                out.push_str(&format!("> {}\n", practice::cut(&plain, 240).replace('\n', " ")));
            }
        }
        out.push('\n');
    }
    Ok(out)
}

/// One note's text (without pictures), a part at a time.
fn read_note(idx: &VaultIndex, s: &Settings, wanted: &str, start: usize) -> Result<String, String> {
    let path = note_path(idx, s, wanted)?;
    let text = practice::without_images(&practice::note_text(idx, &path));
    if text.trim().is_empty() {
        return Ok(format!("Note: [[{}]] ({path}) is empty.", note_title(&path)));
    }
    let mut from = start.min(text.len());
    while !text.is_char_boundary(from) {
        from -= 1;
    }
    let mut to = (from + NOTE_PART).min(text.len());
    while !text.is_char_boundary(to) {
        to -= 1;
    }
    // Stop at the end of a line when one is near, so the next part starts cleanly.
    if to < text.len() {
        if let Some(nl) = text[from..to].rfind('\n').filter(|n| *n > NOTE_PART / 2) {
            to = from + nl + 1;
        }
    }
    let mut out = format!("Note: [[{}]] ({path})", note_title(&path));
    if from > 0 {
        out.push_str(&format!(", from character {from}"));
    }
    out.push_str("\n\n");
    out.push_str(&text[from..to]);
    if to < text.len() {
        out.push_str(&format!("\n\n[{} more characters: read_note with start={to} for the next part]", text.len() - to));
    }
    Ok(out)
}

fn list_topic_notes(idx: &VaultIndex, s: &Settings, topics: &[String], wanted: &str) -> Result<String, String> {
    let Some((page, name)) = topic_page(s, topics, wanted) else {
        return Err(format!("“{wanted}” is not one of the topics. The topics are: {}.", topics.join("; ")));
    };
    let folder = format!("{}/", s.topics.trim_end_matches('/'));
    let links = idx.links();
    let mut notes: Vec<String> = links
        .backlinks
        .get(&page)
        .map(|v| v.iter().filter(|p| !left_out(s, p) && !p.starts_with(&folder) && !p.to_lowercase().ends_with(" - index.md")).cloned().collect())
        .unwrap_or_default();
    notes.sort();
    notes.dedup();
    let mut out = format!("Topic: {name}\n\nTopic page:\n{}\n\n", practice::cut(&practice::note_text(idx, &page), 3000));
    out.push_str(&format!("{} notes on this topic:\n", notes.len()));
    for n in notes.iter().take(120) {
        out.push_str(&format!("- [[{}]] ({n})\n", note_title(n)));
    }
    if notes.len() > 120 {
        out.push_str(&format!("…and {} more.\n", notes.len() - 120));
    }
    Ok(out)
}

/// A paper as asked for ("1", "paper 2"), lower case, for matching: "paper 1".
fn paper_wanted(p: &str) -> String {
    let p = p.trim().to_lowercase();
    if !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric()) && p.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        format!("paper {p}")
    } else {
        p
    }
}

fn search_questions(qs: &[Question], query: &str, topic: &str, paper: &str, marks: Option<i64>, limit: usize) -> String {
    let ts = terms(query);
    let topic = topic.trim().to_lowercase();
    let paper = paper_wanted(paper);
    let mut found: Vec<(usize, &Question)> = qs
        .iter()
        .filter(|q| q.source == "paper")
        .filter(|q| topic.is_empty() || q.topics.iter().any(|t| t.to_lowercase() == topic))
        .filter(|q| paper.is_empty() || paper_label(q).is_some_and(|l| l.to_lowercase() == paper))
        .filter(|q| marks.is_none_or(|m| q.marks == m))
        .filter_map(|q| {
            if ts.is_empty() {
                return Some((0, q));
            }
            let hay = format!("{} {} {} {}", q.text, q.scheme, q.options.join(" "), q.style).to_lowercase();
            let n = ts.iter().filter(|t| hay.contains(t.as_str())).count();
            (n > 0).then_some((n, q))
        })
        .collect();
    if found.is_empty() {
        return "No past paper questions match. Try fewer filters or other words.".into();
    }
    found.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out = format!("{} past paper questions match; {} shown:\n\n", found.len(), found.len().min(limit));
    for (_, q) in found.iter().take(limit) {
        let what = if q.style.trim().is_empty() { practice::TYPES.iter().find(|t| t.0 == q.qtype).map(|t| t.1).unwrap_or("question").to_string() } else { q.style.clone() };
        out.push_str(&format!("### {}{} · {} marks · {what} · id {}\n", q.paper_title, if q.number.is_empty() { String::new() } else { format!(" Q{}", q.number) }, q.marks, q.id));
        if !q.topics.is_empty() {
            out.push_str(&format!("Topics: {}\n", q.topics.join(", ")));
        }
        if !q.spec.is_empty() {
            out.push_str(&format!("Specification: {}\n", q.spec.join(", ")));
        }
        out.push_str(&format!("{}\n", practice::cut(&q.text, 1500)));
        if !q.options.is_empty() {
            out.push_str(&format!("Options: {}\n", options(&q.options)));
        }
        if !q.correct.is_empty() {
            out.push_str(&format!("Correct: {}\n", q.correct.iter().filter_map(|i| q.options.get(*i)).cloned().collect::<Vec<_>>().join("; ")));
        }
        if !q.blanks.is_empty() {
            out.push_str(&format!("Accepted answers: {}\n", q.blanks.iter().enumerate().map(|(i, b)| format!("({}) {}", i + 1, b.join(" / "))).collect::<Vec<_>>().join("; ")));
        }
        if !q.scheme.trim().is_empty() {
            out.push_str(&format!("Mark scheme:\n{}\n", practice::cut(&q.scheme, 2000)));
        }
        out.push('\n');
    }
    out
}

fn options(o: &[String]) -> String {
    o.iter().enumerate().map(|(i, x)| format!("{}) {x}", (b'A' + i as u8) as char)).collect::<Vec<_>>().join("; ")
}

/// One marked answer as text: the question, what the student wrote, the marks and the feedback.
fn answer_text(q: &Question, a: &practice::Attempt) -> String {
    let day = chrono::DateTime::from_timestamp(a.created_at, 0).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default();
    let what = if q.style.trim().is_empty() { q.qtype.clone() } else { q.style.clone() };
    let mut out = format!("### {day} · {} of {} marks · {what}\n", a.marks.unwrap_or(0), a.total);
    if !q.topics.is_empty() {
        out.push_str(&format!("Topics: {}\n", q.topics.join(", ")));
    }
    if !q.paper_title.is_empty() {
        out.push_str(&format!("From: {}{}\n", q.paper_title, if q.number.is_empty() { String::new() } else { format!(" Q{}", q.number) }));
    }
    out.push_str(&format!("Question: {}\n", practice::cut(&q.text, 800)));
    if !q.options.is_empty() {
        out.push_str(&format!("Options: {}\n", options(&q.options)));
    }
    let ans = &a.answer;
    let given = if let Some(t) = ans.get("text").and_then(Value::as_str) {
        t.to_string()
    } else if let Some(b) = ans.get("blanks").and_then(Value::as_array) {
        b.iter().enumerate().map(|(i, x)| format!("({}) {}", i + 1, x.as_str().unwrap_or(""))).collect::<Vec<_>>().join("; ")
    } else if let Some(i) = ans.get("choice").and_then(Value::as_u64) {
        q.options.get(i as usize).cloned().unwrap_or_default()
    } else if let Some(c) = ans.get("choices").and_then(Value::as_array) {
        c.iter().filter_map(Value::as_u64).filter_map(|i| q.options.get(i as usize).cloned()).collect::<Vec<_>>().join("; ")
    } else if let Some(f) = a.feedback.get("formula").and_then(Value::as_str) {
        f.to_string()
    } else {
        String::new()
    };
    out.push_str(&format!("Their answer: {}\n", if given.trim().is_empty() { "(nothing)".to_string() } else { practice::cut(&given, 2000) }));
    if let Some(f) = a.feedback.get("feedback").and_then(Value::as_str).filter(|f| !f.trim().is_empty()) {
        out.push_str(&format!("Feedback: {}\n", practice::cut(f, 1200)));
    }
    if let Some(m) = a.feedback.get("missed").and_then(Value::as_array).filter(|m| !m.is_empty()) {
        out.push_str(&format!("Missed: {}\n", m.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; ")));
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_terms() {
        assert_eq!(terms("What is RAID mirroring?"), vec!["raid", "mirroring"]);
        assert_eq!(terms("\"cloud storage\" evaluate the cost"), vec!["cloud storage", "evaluate", "cost"]);
        assert_eq!(terms("explain the"), Vec::<String>::new());
        assert_eq!(terms("IPv4 vs IPv6"), vec!["ipv4", "vs", "ipv6"]);
    }

    #[test]
    fn note_names() {
        assert_eq!(note_title("Unit 1/Lesson 3.md"), "Lesson 3");
        assert_eq!(note_title("[[Topics/Encryption|enc]]"), "Encryption");
        assert_eq!(paper_wanted("2"), "paper 2");
        assert_eq!(paper_wanted("Paper 1"), "paper 1");
    }
}
