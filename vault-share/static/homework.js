// Homework. On every homework page, dates are shown in the reader's own time zone. On a vault's "Set homework" page
// (admins), this draws the form and who has handed each piece of work in. Talks to /v/{id}/api/homework
// (src/handlers/homework.rs). Question HTML comes from the server already sanitised.
(() => {
  "use strict";
  const when = (ts) => new Date(ts * 1000).toLocaleString(undefined, { weekday: "short", day: "numeric", month: "short", year: "numeric", hour: "2-digit", minute: "2-digit" });
  document.querySelectorAll("time[data-ts]").forEach((t) => {
    const ts = Number(t.dataset.ts);
    t.textContent = when(ts);
    t.dateTime = new Date(ts * 1000).toISOString();
  });

  const host = document.querySelector("[data-homework]");
  if (!host) return;
  const base = `/v/${host.dataset.vault}/api`;
  const csrf = host.dataset.csrf;
  const $ = (sel) => host.querySelector(sel);
  const form = $("[data-hw-form]");
  const plural = (n, w) => `${n} ${w}${n === 1 ? "" : "s"}`;

  async function api(method, path, body) {
    const res = await fetch(`${base}/${path}`, {
      method,
      credentials: "same-origin",
      headers: { "X-CSRF-Token": csrf, Accept: "application/json", ...(body !== undefined ? { "Content-Type": "application/json" } : {}) },
      body: body !== undefined ? JSON.stringify(body) : undefined,
    });
    let data = null;
    try { data = await res.json(); } catch { /* not JSON */ }
    if (!res.ok) throw new Error((data && data.error) || (res.status === 401 ? "Your session expired. Reload the page and sign in again." : `The server answered ${res.status}.`));
    return data;
  }
  function make(tag, cls, text) {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text !== undefined && text !== null) e.textContent = text;
    return e;
  }
  const textOf = (html) => { const d = make("div"); d.innerHTML = html || ""; return d.textContent.replace(/\{\{\d+\}\}/g, "___").replace(/\s+/g, " ").trim(); };

  // ---------- the date: a week from now, at the end of the day, in local time ----------
  const localValue = (d) => new Date(d.getTime() - d.getTimezoneOffset() * 60000).toISOString().slice(0, 16);
  function defaultDue() {
    const d = new Date();
    d.setDate(d.getDate() + 7);
    d.setHours(23, 59, 0, 0);
    return localValue(d);
  }
  form.due.value = defaultDue();

  // ---------- the choices ----------
  let meta = null;
  function ticks(box, values, on) {
    box.querySelectorAll("label, p").forEach((x) => x.remove());
    for (const v of values) {
      const l = make("label", "check");
      const c = make("input");
      c.type = "checkbox";
      c.value = String(v.value);
      c.checked = on(v.value);
      l.append(c, document.createTextNode(v.label));
      box.appendChild(l);
    }
    if (!values.length) box.appendChild(make("p", "small muted", "This vault has no topics yet, so questions are written from all its notes."));
  }
  const ticked = (box) => [...box.querySelectorAll("input:checked")].map((c) => c.value);
  const kind = () => form.querySelector("[name=kind]:checked").value;
  host.querySelectorAll("[data-hw-all]").forEach((b) => b.addEventListener("click", () => {
    $("[data-hw-topics]").querySelectorAll("input").forEach((c) => { c.checked = b.dataset.hwAll === "1"; });
  }));

  /** A quiz starts with quick questions; a test with every type and mark level. */
  function presets() {
    if (!meta) return;
    const test = kind() === "test";
    const quick = ["single", "multi", "fill"];
    ticks($("[data-hw-types]"), meta.types.map((t) => ({ value: t.id, label: t.label })), (v) => test || quick.includes(v));
    const low = meta.markLevels.filter((m) => m <= 2);
    ticks($("[data-hw-marks]"), meta.markLevels.map((m) => ({ value: m, label: plural(m, "mark") })), (v) => test || !low.length || low.includes(v));
    form.count.value = test ? "12" : "10";
  }

  function showKind() {
    const k = kind();
    const section = k === "test" ? "quiz" : k;
    host.querySelectorAll("[data-hw-section]").forEach((s) => { s.hidden = s.dataset.hwSection !== section; });
    if (section === "quiz") presets();
    if (section === "retrieval") loadDocuments();
    if (section === "past_paper" && !pick.loaded) loadHub();
  }
  form.querySelectorAll("[name=kind]").forEach((r) => r.addEventListener("change", showKind));

  let documentsLoaded = false;
  async function loadDocuments() {
    if (documentsLoaded) return;
    documentsLoaded = true;
    try {
      const r = await api("GET", "practice/resources");
      form.note.replaceChildren(new Option(r.resources.length ? "Choose a document" : "No documents with a topic yet", ""));
      for (const d of r.resources) form.note.appendChild(new Option(d.topics.length ? `${d.title} (${d.topics.join(", ")})` : d.title, d.note));
    } catch (e) {
      documentsLoaded = false;
      showError(e.message);
    }
  }

  // ---------- picking past paper questions ----------
  const pick = { chosen: new Map(), offset: 0, loaded: false, run: 0, timer: 0 };
  function drawPicked() {
    const marks = [...pick.chosen.values()].reduce((n, m) => n + m, 0);
    $("[data-hw-picked]").textContent = pick.chosen.size ? `${plural(pick.chosen.size, "question")} chosen, ${plural(marks, "mark")} in all.` : "No questions chosen.";
  }
  async function loadHub(more = false) {
    const run = ++pick.run;
    pick.loaded = true;
    if (!more) pick.offset = 0;
    const p = new URLSearchParams({ source: "paper", offset: String(pick.offset) });
    if ($("[data-hw-q]").value.trim()) p.set("q", $("[data-hw-q]").value.trim());
    if ($("[data-hw-paper]").value) p.set("paper", $("[data-hw-paper]").value);
    if ($("[data-hw-topic]").value) p.set("topics", $("[data-hw-topic]").value);
    let r;
    try { r = await api("GET", `practice/hub?${p}`); } catch (e) { showError(e.message); return; }
    if (run !== pick.run) return;
    const list = $("[data-hw-hub]");
    if (!more) list.replaceChildren();
    for (const q of r.questions) {
      const li = make("li");
      const l = make("label", "check hw-pick-item");
      const c = make("input");
      c.type = "checkbox";
      c.checked = pick.chosen.has(q.id);
      c.addEventListener("change", () => {
        if (c.checked) pick.chosen.set(q.id, q.marks); else pick.chosen.delete(q.id);
        drawPicked();
      });
      const words = make("span");
      words.append(make("span", "small muted", `${q.paper || "Past paper"}${q.number ? ` · Q${q.number}` : ""} · ${plural(q.marks, "mark")}`), make("span", "hw-pick-text", textOf(q.html)));
      l.append(c, words);
      li.appendChild(l);
      list.appendChild(li);
    }
    pick.offset += r.questions.length;
    if (!list.children.length) list.appendChild(make("li", "small muted", "No past paper questions match. An admin adds past papers under Admin → Past papers."));
    $("[data-hw-more]").hidden = pick.offset >= r.total || !r.questions.length;
  }
  $("[data-hw-q]").addEventListener("input", () => { window.clearTimeout(pick.timer); pick.timer = window.setTimeout(() => loadHub(), 300); });
  // Enter in the search box searches; it does not set the homework.
  $("[data-hw-q]").addEventListener("keydown", (e) => { if (e.key === "Enter") { e.preventDefault(); loadHub(); } });
  $("[data-hw-paper]").addEventListener("change", () => loadHub());
  $("[data-hw-topic]").addEventListener("change", () => loadHub());
  $("[data-hw-more]").addEventListener("click", () => loadHub(true));

  // ---------- setting it ----------
  function showError(text) {
    const p = $("[data-hw-error]");
    p.textContent = text;
    p.hidden = !text;
    if (text) p.scrollIntoView({ block: "nearest" });
  }
  form.addEventListener("submit", async (e) => {
    e.preventDefault();
    showError("");
    const k = kind();
    const title = form.elements.title.value.trim();
    if (!title) { showError("Give the homework a title."); form.elements.title.focus(); return; }
    const due = new Date(form.due.value).getTime();
    if (!Number.isFinite(due)) { showError("Choose the date and time it is to be completed by."); form.due.focus(); return; }
    const body = { kind: k, title, instructions: form.instructions.value, due_at: Math.floor(due / 1000) };
    if (k === "quiz" || k === "test") {
      body.quiz = {
        topics: ticked($("[data-hw-topics]")),
        types: ticked($("[data-hw-types]")),
        marks: ticked($("[data-hw-marks]")).map(Number),
        difficulty: form.difficulty.value,
        count: Math.max(1, Math.min(30, parseInt(form.count.value, 10) || 1)),
        use_papers: !!(meta && meta.paperQuestions),
        focus: form.focus.value,
        source: form.source.value,
      };
    } else if (k === "retrieval") {
      if (!form.note.value) { showError("Choose the document."); return; }
      body.note = form.note.value;
      body.count = parseInt(form.retrieval_count.value, 10) || 8;
    } else {
      if (!pick.chosen.size) { showError("Choose at least one past paper question."); return; }
      body.question_ids = [...pick.chosen.keys()];
    }
    const btn = $("[data-hw-submit]");
    btn.disabled = true;
    try {
      await api("POST", "homework", body);
      form.elements.title.value = "";
      form.instructions.value = "";
      pick.chosen.clear();
      host.querySelectorAll("[data-hw-hub] input").forEach((c) => { c.checked = false; });
      drawPicked();
      await loadSet();
      $("[data-hw-set]").scrollIntoView({ behavior: "smooth", block: "start" });
    } catch (err) {
      showError(err.message);
    } finally {
      btn.disabled = false;
    }
  });

  // ---------- the work set, and who has done it ----------
  const open = new Set(); // ids whose table of users is open
  const previews = new Map(); // id -> the list of its questions, kept while the page redraws
  let poll = 0;

  function statusCell(r) {
    const td = make("td");
    const [text, cls] = r.state === "done" ? ["Completed", "ok"]
      : r.state === "marking" ? ["Handed in, being marked", ""]
        : r.state === "failed" ? ["Handed in, could not be marked", "bad"]
          : r.state === "started" ? ["Started, not handed in", ""]
            : ["Not started", ""];
    td.appendChild(make("span", `pill ${cls}`, text));
    if (r.late) td.append(" ", make("span", "pill bad", "Late"));
    if (r.overdue) td.append(" ", make("span", "pill bad", "Overdue"));
    return td;
  }

  function resultsTable(h) {
    const wrap = make("div", "table-wrap");
    if (!h.rows.length) { wrap.appendChild(make("p", "small muted", "No standard users can open this vault yet. Choose its users under Admin → Accounts → Manage.")); return wrap; }
    const table = make("table", "table small");
    const head = make("tr");
    for (const c of ["User", "Status", "Score", "Handed in"]) head.appendChild(make("th", "", c));
    const thead = make("thead");
    thead.appendChild(head);
    const tbody = make("tbody");
    for (const r of h.rows) {
      const tr = make("tr");
      const name = make("td", "", r.user);
      if (!r.assigned) name.append(" ", make("span", "muted", "(no longer assigned)"));
      const score = make("td", "nowrap", r.score === null ? "–" : `${r.score} / ${r.total}${r.total ? ` (${Math.round((r.score / r.total) * 100)}%)` : ""}`);
      if (r.note) score.appendChild(make("span", "muted small hw-note", r.note));
      tr.append(name, statusCell(r), score, make("td", "nowrap", r.submittedAt ? when(r.submittedAt) : "–"));
      tbody.appendChild(tr);
    }
    table.append(thead, tbody);
    wrap.appendChild(table);
    return wrap;
  }

  async function togglePreview(h, box, btn) {
    if (previews.has(h.id)) {
      previews.delete(h.id);
      box.replaceChildren();
      btn.textContent = "Show the questions";
      return;
    }
    btn.disabled = true;
    try {
      const r = await api("GET", `homework/${h.id}`);
      const ol = make("ol", "hw-preview");
      for (const q of r.questions) {
        const li = make("li");
        const body = make("div", "prose");
        body.innerHTML = q.html;
        li.append(make("span", "small muted", plural(q.marks, "mark")), body);
        if (q.options && q.options.length) {
          const ul = make("ul");
          q.options.forEach((o, i) => ul.appendChild(make("li", (q.correct || []).includes(i) ? "hw-right" : "", `${(q.correct || []).includes(i) ? "✓ " : ""}${o}`)));
          li.appendChild(ul);
        }
        if (q.accepted && q.accepted.length) li.appendChild(make("p", "small", `Answers: ${q.accepted.map((b, i) => `(${i + 1}) ${b[0]}`).join(" · ")}`));
        if (q.calc && q.calc.formula) li.appendChild(make("p", "small", `Answer: ${q.calc.answer} (${q.calc.formula})`));
        if (q.schemeHtml) {
          const d = make("details");
          const scheme = make("div", "prose small");
          scheme.innerHTML = q.schemeHtml;
          d.append(make("summary", "small", "Mark scheme"), scheme);
          li.appendChild(d);
        }
        ol.appendChild(li);
      }
      previews.set(h.id, ol);
      box.replaceChildren(ol);
      btn.textContent = "Hide the questions";
    } catch (e) {
      box.replaceChildren(make("p", "alert error small", e.message));
    } finally {
      btn.disabled = false;
    }
  }

  function setCard(h) {
    const card = make("article", "card hw-card");
    card.append(make("p", "hw-kicker muted small", `${h.kindLabel} · ${h.questions ? plural(h.questions, "question") : "questions to come"}${h.setBy ? ` · set by ${h.setBy}` : ""}`), make("h3", "", h.title));
    const due = make("p", "hw-due", "Complete by ");
    due.appendChild(make("strong", "", when(h.dueAt)));
    if (h.dueAt * 1000 < Date.now()) due.append(" ", make("span", "pill", "Date passed"));
    card.appendChild(due);
    if (h.instructions) card.appendChild(make("p", "hw-instructions small", h.instructions));
    if (h.status === "generating") card.appendChild(make("p", "alert ok small", "Claude is writing the questions. Users see this homework once they are ready."));
    if (h.status === "failed") card.appendChild(make("p", "alert error small", `Not set: ${h.error || "the questions could not be written."} Delete it and set it again.`));
    if (h.status === "ready" && h.asked && h.questions < h.asked) card.appendChild(make("p", "small muted", `You asked for ${plural(h.asked, "question")}; ${h.questions} could be made.`));
    if (h.status === "ready") {
      const handedIn = h.rows.filter((r) => ["done", "marking", "failed"].includes(r.state));
      const marked = h.rows.filter((r) => r.state === "done" && r.total);
      const average = marked.length ? ` · average ${Math.round(marked.reduce((n, r) => n + (r.score / r.total) * 100, 0) / marked.length)}%` : "";
      const d = make("details", "hw-results");
      d.open = open.has(h.id);
      d.addEventListener("toggle", () => { if (d.open) open.add(h.id); else open.delete(h.id); });
      d.append(make("summary", "", `${handedIn.length} of ${h.rows.length} handed in${average}`), resultsTable(h));
      card.appendChild(d);
    }
    const actions = make("div", "btn-row");
    const box = make("div");
    if (h.status === "ready") {
      const show = make("button", "", previews.has(h.id) ? "Hide the questions" : "Show the questions");
      show.type = "button";
      show.addEventListener("click", () => togglePreview(h, box, show));
      if (previews.has(h.id)) box.appendChild(previews.get(h.id));
      const change = make("span", "hw-change");
      const input = make("input", "hw-when");
      input.type = "datetime-local";
      input.value = localValue(new Date(h.dueAt * 1000));
      input.setAttribute("aria-label", `New completion date for ${h.title}`);
      const save = make("button", "", "Change date");
      save.type = "button";
      save.addEventListener("click", async () => {
        const t = new Date(input.value).getTime();
        if (!Number.isFinite(t)) return;
        try { await api("PUT", `homework/${h.id}/due`, { due_at: Math.floor(t / 1000) }); await loadSet(); } catch (e) { window.alert(e.message); }
      });
      change.append(input, save);
      actions.append(show, change);
    }
    const del = make("button", "danger", "Delete");
    del.type = "button";
    // Two presses, so one slip does not remove the record of who did it.
    del.addEventListener("click", async () => {
      if (!del.dataset.sure) {
        del.dataset.sure = "1";
        del.textContent = "Press again to delete";
        window.setTimeout(() => { delete del.dataset.sure; del.textContent = "Delete"; }, 4000);
        return;
      }
      del.disabled = true;
      try { await api("DELETE", `homework/${h.id}`); await loadSet(); } catch (e) { del.disabled = false; window.alert(e.message); }
    });
    actions.appendChild(del);
    card.append(actions, box);
    return card;
  }

  let seen = "";
  async function loadSet() {
    window.clearTimeout(poll);
    let r;
    try { r = await api("GET", "homework"); } catch (e) { $("[data-hw-status]").textContent = e.message; return; }
    $("[data-hw-students]").textContent = r.students.length
      ? `Goes to the ${plural(r.students.length, "user")} assigned to this vault: ${r.students.join(", ")}.`
      : "No standard users can open this vault yet. Choose its users under Admin → Accounts → Manage; homework set now will reach them when you do.";
    // Redraw only when something changed, so a date being typed or a table being read is left alone.
    const now = JSON.stringify(r.homework);
    if (now !== seen) {
      seen = now;
      $("[data-hw-set]").replaceChildren(...r.homework.map(setCard));
    }
    $("[data-hw-status]").textContent = r.homework.length ? "" : "Nothing set in this vault yet.";
    // Quickly while questions are being written or answers marked; otherwise now and then, as users hand work in.
    const busy = r.homework.some((h) => h.status === "generating" || h.rows.some((x) => x.state === "marking"));
    poll = window.setTimeout(() => { if (document.hidden) { poll = window.setTimeout(loadSet, 5000); return; } loadSet(); }, busy ? 3000 : 30000);
  }

  // ---------- start ----------
  (async () => {
    try {
      meta = await api("GET", "practice/meta");
      ticks($("[data-hw-topics]"), meta.topics.map((t) => ({ value: t, label: t })), () => true);
      for (const t of meta.topics) $("[data-hw-topic]").appendChild(new Option(t, t));
      for (const p of meta.papers) $("[data-hw-paper]").appendChild(new Option(p.title, String(p.id)));
      if (!meta.paperQuestions) {
        for (const o of form.source.options) o.disabled = o.value !== "claude";
      }
      showKind();
    } catch (e) {
      showError(`The page could not load: ${e.message}`);
    }
    loadSet();
  })();
})();
