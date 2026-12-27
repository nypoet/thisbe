"use strict";

// Text from other people is only ever added as text, never as HTML.
function h(tag, options, ...children) {
  const node = document.createElement(tag);
  for (const [name, value] of Object.entries(options ?? {})) {
    if (value === undefined || value === false || value === null) continue;
    if (name.startsWith("on")) node.addEventListener(name.slice(2), value);
    else node.setAttribute(name, value === true ? "" : value);
  }
  node.append(...children.flat(Infinity).filter((child) => child !== null && child !== undefined && child !== false));
  return node;
}

const $ = (id) => document.getElementById(id);
const problem = $("problem");
const dialog = $("dialog");
const KEY = "thisbe-key";
const CLOSED = "thisbe-closed";
let state = null;
/** What is open beside the list, such as ["note", "4f…"]. */
let current = null;
/** What each part of the page was last drawn from. */
const drawn = {};
/** Text typed into a note that is not saved yet, so that looking at something else doesn't lose it. */
const unsaved = {};

// The sign-in link has the key after the #. It is kept for this browser and removed from the address.
if (/^#[0-9a-f]{64}$/.test(location.hash)) {
  localStorage.setItem(KEY, location.hash.slice(1));
  history.replaceState(null, "", "/#notes");
}

async function request(path, body) {
  const response = await fetch(path, {
    method: body ? "POST" : "GET",
    headers: {
      Authorization: `Bearer ${localStorage.getItem(KEY) ?? ""}`,
      ...(body && { "Content-Type": "application/json" }),
    },
    body: body && JSON.stringify(body),
  });
  if (response.status === 401) throw new Error("You are not signed in. Run “thisbe web” and open the link it shows.");
  const answer = await response.json().catch(() => ({ error: "Thisbe gave an unexpected answer." }));
  if (!response.ok) throw new Error(sentence(answer.error));
  return answer;
}

const act = (action, input = {}) => request(`/api/do/${action}`, input);
const sentence = (text) => text.charAt(0).toUpperCase() + text.slice(1) + (/[.?!]$/.test(text) ? "" : ".");

async function refresh() {
  try {
    state = await request("/api/state");
    problem.hidden = true;
  } catch (error) {
    const lost = error instanceof TypeError;
    problem.textContent = lost ? "Thisbe is not answering. Is it running? Try “thisbe start”." : error.message;
    problem.hidden = false;
    return;
  }
  render();
}

/** Draws a part again only if it changed, so that selected text, focus and typed passwords survive. */
function draw(id, from, make) {
  const next = JSON.stringify(from);
  if (drawn[id] === next) return;
  drawn[id] = next;
  const node = $(id);
  const focused = node.contains(document.activeElement) ? document.activeElement.id : null;
  node.replaceChildren(...make().flat(Infinity).filter(Boolean));
  if (focused) $(focused)?.focus({ preventScroll: true });
}

function render() {
  if (!state) return;
  const { now, ...rest } = state;
  const minute = Math.floor(now / 60);
  const settings = location.hash === "#settings";
  $("home").hidden = settings;
  $("settings").hidden = !settings;
  for (const link of document.querySelectorAll("nav a")) {
    if ((link.hash === "#settings") === settings) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
  document.title = state.drafts.length ? `(${state.drafts.length}) Thisbe` : "Thisbe";
  if (settings) return draw("settings", rest, settingsPage);

  const asked = location.hash.slice(1).split("/");
  const chosen = asked.length === 2;
  // Closing the reading area lasts until something is opened again.
  if (chosen) localStorage.removeItem(CLOSED);
  const closed = localStorage.getItem(CLOSED) !== null;
  if (chosen) current = asked;
  else if (closed) current = null;
  else if (!current || !panes[current[0]](current[1])) current = first();
  // On a narrow screen, what was chosen covers the list.
  $("home").classList.toggle("chosen", chosen);
  $("home").classList.toggle("closed", closed);
  const pane = current && panes[current[0]](current[1]);
  draw("people", [minute, current, state.people, state.mine, state.hooks], peopleList);
  draw("list", [minute, current, state.drafts, state.notes, state.refused_notes, state.last_sync, state.notes_repo], noteList);
  draw("pane", [current, pane ? pane.from : null], () => [back(), closeButton(), pane ? pane.make() : nothing(chosen)]);
}

const first = () => (state.drafts.length ? ["draft", state.drafts[0].id] : state.notes.length ? ["note", state.notes[0].id] : null);
const go = (...to) => { location.hash = to.join("/"); };
const back = () => h("a", { class: "back", href: "#notes" }, "‹ All notes");
const closeButton = () => h("button", { type: "button", class: "close", "aria-label": "Close", title: "Close", onclick: () => {
  localStorage.setItem(CLOSED, "");
  if (location.hash === "#notes") render();
  else go("notes");
  $("list").focus({ preventScroll: true });
} }, "×");
const nothing = (chosen) => quiet(chosen ? "This is no longer here." : "Notes you and others share appear here.");

function ago(time) {
  const seconds = Math.max(0, state.now - time);
  if (seconds < 60) return "just now";
  if (seconds < 3600) return `${Math.floor(seconds / 60)} min ago`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)} h ago`;
  const days = Math.floor(seconds / 86400);
  return days === 1 ? "1 day ago" : `${days} days ago`;
}

const quiet = (...text) => h("p", { class: "quiet" }, ...text);
const button = (text, onclick, kind = "") => h("button", { type: "button", class: `button ${kind}`, onclick }, text);
const findNote = (id) => state.notes.find((note) => note.id === id);
const byline = (...parts) => quiet(parts.filter(Boolean).join(" · "));
/** Marks the entry whose details are open. */
const isOpen = (...entry) => (current?.join("/") === entry.join("/") ? "true" : undefined);

// People

function everyone() {
  const others = state.people.map((person) => ({ ...person, id: person.machine, seen: person.online ? "Online" : person.last_seen ? `Last seen ${ago(person.last_seen)}` : "Nothing received yet" }));
  return [...others, { id: "you", name: "You", online: true, sessions: state.mine, seen: "", version: state.version }];
}

function peopleList() {
  return [h("h2", {}, "People"),
    h("ul", {}, everyone().map((person) => {
      const latest = person.sessions[0];
      const held = person.sessions.some((session) => session.blocked) || (person.id === "you" && state.hooks.some((hook) => hook.problem));
      const working = person.online && person.sessions.some((session) => session.activity === "working");
      const text = !person.online ? person.seen : latest ? latest.summary ?? latest.project ?? "" : "No agent at work";
      return h("li", {}, h("a", { href: `#person/${person.id}`, id: `person-${person.id}`, "aria-current": isOpen("person", person.id) },
        h("span", { class: `dot ${person.online ? "on" : ""}` }),
        h("span", { class: "who" }, h("b", {}, person.name),
          held ? h("span", { class: "error" }, "Problem") : working && h("span", { class: "working" }, "Working")),
        h("span", { class: "quiet what" }, text)));
    })),
    state.people.length === 0 && quiet("Run “thisbe invite” to connect with someone.")];
}

function sessionCard(session, online) {
  if (session.blocked) {
    return h("div", { class: "box" },
      h("h3", {}, `${session.agent} is held back`),
      session.blocked.map((reason) => h("p", { class: "error" }, reason)),
      quiet("Nothing about this session is sent until that is gone."));
  }
  return h("div", { class: "box" },
    h("h3", {}, session.summary ?? "No summary yet"),
    byline(session.activity !== "working" ? "Waiting" : online ? "Working" : "Was working", session.agent, session.project, session.branch, `updated ${ago(session.updated_at)}`),
    session.files.length > 0 && h("ul", { class: "files", "aria-label": "Files being changed" },
      session.files.map((file) => h("li", {}, file)),
      session.more_files > 0 && h("li", {}, `and ${session.more_files} more`)));
}

function personPane(id) {
  const person = everyone().find((one) => one.id === id);
  if (!person) return null;
  const you = id === "you";
  const notes = state.notes.filter((note) => (you ? !note.author : note.author === person.name));
  const hooks = you ? state.hooks.filter((hook) => hook.problem) : [];
  return {
    from: [Math.floor(state.now / 60), person, notes, hooks],
    make: () => [h("h1", {}, person.name), byline(person.seen, person.version && `Thisbe ${person.version}`),
      person.older === "you" && h("p", {}, `Your Thisbe is older than ${person.name}’s. Update yours.`),
      person.older === "them" && h("p", {}, `${person.name}’s Thisbe is older than yours.`),
      you && quiet("This is what the people you are connected with see."),
      hooks.map((hook) => h("p", { class: "error" }, `${hook.agent}’s hooks fail: ${hook.problem}`)),
      person.sessions.length ? person.sessions.map((session) => sessionCard(session, person.online)) : h("p", {}, "No agent is working on a shared project."),
      notes.length > 0 && [h("h2", {}, you ? "Your notes" : `Notes from ${person.name}`), h("ul", { class: "rows" }, notes.map(noteRow))]],
  };
}

// Notes

function noteList() {
  return [
    state.drafts.length > 0 && [h("h2", {}, "Waiting for your approval"),
      h("ul", { class: "rows waiting" }, state.drafts.map((item) => h("li", {},
        h("a", { href: `#draft/${item.id}`, id: `draft-${item.id}`, "aria-current": isOpen("draft", item.id) },
          h("b", {}, item.draft.content.title), byline(`Draft by ${item.draft.agent}`, ago(item.draft.written_at))))))],
    h("div", { class: "heading" }, h("h2", {}, "Notes"), h("a", { class: "button", href: "#write/new" }, "Write a note")),
    state.notes.length
      ? h("ul", { class: "rows" }, state.notes.map(noteRow))
      : quiet("There are no shared notes yet. Write one, or ask your agent to draft one."),
    state.refused_notes > 0 && quiet(`${state.refused_notes} not shown, because the author’s signature does not match.`),
    state.last_sync?.problem && state.notes_repo && h("p", { class: "error" }, `The notes repository could not be synced: ${state.last_sync.problem}`),
  ];
}

function noteRow(note) {
  const replies = state.notes.filter((other) => other.content.reply_to === note.id).length;
  return h("li", {}, h("a", { href: `#note/${note.id}`, "aria-current": isOpen("note", note.id) },
    h("b", {}, note.content.title),
    byline(note.author ?? "You", state.projects.length > 1 && note.content.project, ago(note.written_at),
      replies && (replies === 1 ? "1 reply" : `${replies} replies`), note.hidden && "hidden from your agents"),
    note.blocked.length > 0 && h("p", { class: "error" }, `Not being sent: ${note.blocked.join("; ")}`)));
}

function answerTo(content) {
  if (!content.reply_to) return null;
  const answered = findNote(content.reply_to);
  return h("p", { class: "quiet" }, "Reply to ", answered ? h("a", { href: `#note/${answered.id}` }, answered.content.title) : "a note that is not here");
}

function notePane(id) {
  const note = findNote(id);
  if (!note) return null;
  const { content } = note;
  const replies = state.notes.filter((other) => other.content.reply_to === id);
  const mine = !note.author;
  return {
    from: [Math.floor(state.now / 60), note, replies, content.reply_to && findNote(content.reply_to)],
    make: () => [h("h1", {}, content.title),
      byline(note.author ?? "You", content.project, ago(note.written_at)), answerTo(content),
      h("div", { class: "text" }, content.body),
      h("div", { class: "actions" },
        button("Reply", () => go("reply", id)),
        mine && button("Change", () => go("change", id)),
        mine && button("History", () => go("history", id)),
        mine && button("Remove", () => confirm("Remove this note?",
          "It disappears here and for others. People who already read it may have kept a copy, and older versions stay in the history.",
          "Remove", "remove-note", { id })),
        !mine && button(note.hidden ? "Show to my agents" : "Hide from my agents", async () => {
          await act(note.hidden ? "unhide" : "hide", { id }).catch(() => {});
          refresh();
        })),
      replies.length > 0 && [h("h2", {}, "Replies"), h("ul", { class: "rows" }, replies.map(noteRow))]],
  };
}

function draftPane(id) {
  const item = state.drafts.find((draft) => draft.id === id);
  if (!item) return null;
  const { content, agent, replaces } = item.draft;
  const names = state.people.map((person) => person.name);
  const discard = button("Delete draft", async () => {
    await act("discard", { id }).catch(() => {});
    go("notes");
    refresh();
  });
  return {
    from: [item, names],
    make: () => [h("h1", {}, content.title),
      byline(`Draft by ${agent}`, content.project, replaces && "a new version of your note"), answerTo(content),
      h("div", { class: "text exact" }, content.body),
      item.blocked.length > 0
        ? [h("p", { class: "error" }, `This can’t be sent: ${item.blocked.join("; ")}`), h("div", { class: "actions" }, discard)]
        : [h("p", {}, names.length ? `Share exactly this with ${names.join(", ")}, and anyone you connect with later?` : "Share exactly this with everyone you connect with?"),
          quiet("Their agents, and the companies that run those, may read it."),
          form(passwordField(), "Approve and share", async ({ password }) => {
            await act("approve", { id, seal: item.seal, password });
            return () => go("notes");
          }, discard)]],
  };
}

/** Saved versions of a note, once they have been asked for. */
const histories = {};

function historyPane(id) {
  const note = findNote(id);
  if (!note) return null;
  const from = [id, note.written_at];
  const saved = histories[from];
  if (!saved) {
    histories[from] = "loading";
    act("history", { id }).then(({ versions }) => { histories[from] = versions; }, (error) => { histories[from] = error.message; }).then(render);
  }
  return {
    from: [note, Array.isArray(saved) ? saved : String(saved)],
    make: () => [h("h1", {}, `History of “${note.content.title}”`),
      !Array.isArray(saved) ? quiet(!saved || saved === "loading" ? "Loading…" : saved) : saved.length === 0 ? quiet("No history was saved yet.")
        : saved.toReversed().map((version) => [
          h("h2", {}, `Version ${version.version}`), quiet(ago(version.written_at)),
          version.content && h("div", { class: "text" }, h("b", {}, version.content.title), `\n\n${version.content.body}`)]),
      h("div", { class: "actions" }, button("Back to the note", () => go("note", id)))],
  };
}

function writePane(kind, id) {
  const note = kind === "write" ? null : findNote(id);
  if (kind !== "write" && (!note || (kind === "change" && note.author))) return null;
  const names = note ? [note.content.project] : state.projects.map((item) => item.name);
  const place = `${kind}/${id}`;
  const values = unsaved[place] ?? (kind === "change" ? { title: note.content.title, text: note.content.body } : {});
  const title = kind === "write" ? "Write a note" : kind === "reply" ? `Reply to “${note.content.title}”` : "Change your note";
  return {
    from: [names],
    make: () => names.length === 0
      ? [h("h1", {}, title), h("p", {}, "Share a project first, in ", h("a", { href: "#settings" }, "Settings"), ".")]
      : [h("h1", {}, title), form([
        h("label", { for: "field-name" }, "Project"),
        h("select", { id: "field-name", name: "name" }, names.map((name) => h("option", { selected: name === values.name }, name))),
        ...field("title", "Title", { maxlength: 100, value: values.title }),
        h("label", { for: "field-text" }, "Text"),
        h("textarea", { id: "field-text", name: "text", required: true, maxlength: 8000 }, values.text),
        quiet("Leave out private names, passwords and keys. You see the final text once more before it is shared."),
      ], "Continue", async (written) => {
        const link = kind === "reply" ? { reply_to: id } : kind === "change" ? { replaces: id } : {};
        const answer = await act("draft", { ...written, ...link });
        return () => { delete unsaved[place]; go("draft", answer.id); };
      }, button("Cancel", () => { delete unsaved[place]; if (note) go("note", id); else go("notes"); }))],
  };
}

const panes = {
  person: personPane, note: notePane, draft: draftPane, history: historyPane,
  write: (id) => writePane("write", id), reply: (id) => writePane("reply", id), change: (id) => writePane("change", id),
};

$("pane").addEventListener("input", (event) => {
  const written = event.target.form?.elements;
  if (written?.text && current) unsaved[current.join("/")] = { name: written.name.value, title: written.title.value, text: written.text.value };
});

// Forms

/** A form that stays open and says what is wrong if it doesn't work. */
function form(fields, label, submit, ...others) {
  const error = h("p", { class: "error", role: "alert" });
  const send = h("button", { class: "button main" }, label);
  return h("form", {
    onsubmit: async (event) => {
      event.preventDefault();
      const { elements } = event.target;
      send.disabled = true;
      error.textContent = "";
      try {
        const next = await submit(Object.fromEntries(new FormData(event.target)));
        if (elements.password) elements.password.value = "";
        await refresh();
        next?.();
      } catch (reason) {
        error.textContent = reason.message;
        if (elements.password) { elements.password.value = ""; elements.password.focus(); }
      } finally {
        send.disabled = false;
      }
    },
  }, fields, error, h("div", { class: "actions" }, send, others));
}

const field = (name, label, options = {}) => [
  h("label", { for: `field-${name}` }, label),
  h("input", { id: `field-${name}`, name, required: true, autocomplete: "off", ...options }),
];
const passwordField = () => field("password", "Approval password", { type: "password" });


function confirm(title, text, label, action, input, fields = []) {
  dialog.replaceChildren(h("h2", { id: "dialog-title" }, title), ...(text ? [h("p", {}, text)] : []),
    form([...fields, ...passwordField()], label, async (values) => {
      await act(action, { ...input, ...values });
      return () => { dialog.close(); if (action === "remove-note") go("notes"); };
    }, button("Cancel", () => dialog.close())));
  dialog.showModal();
}

dialog.setAttribute("aria-labelledby", "dialog-title");
// Nothing typed there is kept.
dialog.addEventListener("close", () => dialog.replaceChildren());

// Dividers

/** Lets a part of the page be made wider or narrower, by dragging or with the arrow keys. */
function divider(name, usual, least, most) {
  const line = $(`${name}-divider`);
  const saved = `thisbe-width-${name}`;
  const set = (width) => {
    const fits = Math.round(Math.min(most, Math.max(least, width)));
    $("home").style.setProperty(`--${name}`, `${fits}px`);
    line.setAttribute("aria-valuenow", fits);
    return fits;
  };
  const keep = (width) => localStorage.setItem(saved, set(width));
  const now = () => $(name).getBoundingClientRect().width;
  line.setAttribute("aria-valuemin", least);
  line.setAttribute("aria-valuemax", most);
  set(Number(localStorage.getItem(saved)) || usual);

  line.addEventListener("pointerdown", (event) => {
    if (event.button !== 0) return;
    event.preventDefault();
    line.setPointerCapture(event.pointerId);
    const offset = now() - event.clientX;
    const move = (to) => set(to.clientX + offset);
    line.classList.add("moving");
    line.addEventListener("pointermove", move);
    line.addEventListener("lostpointercapture", () => {
      line.classList.remove("moving");
      line.removeEventListener("pointermove", move);
      keep(now());
    }, { once: true });
  });
  line.addEventListener("dblclick", () => keep(usual));
  line.addEventListener("keydown", (event) => {
    const step = { ArrowLeft: -16, ArrowRight: 16 }[event.key];
    if (!step) return;
    event.preventDefault();
    keep(now() + step);
  });
}
divider("people", 225, 130, 420);
divider("list", 315, 200, 720);

// Settings

function settingsPage() {
  const list = (items, empty) => (items.length ? h("ul", { class: "rows" }, items) : quiet(empty));
  const row = (label, name, details, text, action) => h("li", {},
    h("div", { class: "grow" }, h("b", {}, name), details),
    button(label, () => confirm(`${label} “${name}”?`, text, label, action, { name })));
  return [
    h("h1", {}, "Settings"),
    h("section", {},
      h("div", { class: "heading" }, h("h2", {}, "Projects"), button("Share a project", () => confirm("Share a project",
        "Everyone you are connected with sees what your agents do in it: a summary, the branch and the names of changed files.",
        "Share", "add-project", {}, [
          ...field("name", "Name that others see", { maxlength: 40 }),
          ...field("folder", "Folder on this computer, the top of its git repository", { placeholder: "/home/you/code/project" }),
        ]))),
      list(state.projects.map((project) => row("Stop sharing", project.name,
        [h("p", { class: "quiet" }, h("code", {}, project.folder)), project.missing && h("p", { class: "error" }, "This folder is gone.")],
        "Others no longer see this project. They keep what they already received.", "remove-project")),
        "No project is shared, so nothing is sent.")),
    h("section", {},
      h("h2", {}, "People"),
      list(state.people.map((person) => row("Remove", person.name, quiet("Machine ", h("code", {}, person.machine)),
        "You stop sharing with each other, and what they sent is deleted here. They keep what they already received.", "remove-person")),
        "You are not connected with anyone."),
      quiet("To connect with someone, run ", h("code", {}, "thisbe invite"), " in a terminal.")),
    h("section", {},
      h("div", { class: "heading" }, h("h2", {}, "Private words"), button("Add a word", () => confirm("Add a private word",
        "A status or note that contains it is never sent.", "Add", "add-word", {}, field("name", "Word or name", { maxlength: 60 })))),
      list(state.words.map((word) => row("Remove", word, null, "It can be sent again.", "remove-word")),
        "Add names that should never be sent, such as clients or private projects.")),
  ];
}

window.addEventListener("hashchange", () => {
  render();
  scrollTo(0, 0);
  const place = $("settings").hidden ? $("pane") : $("settings");
  place.scrollTop = 0;
  if (location.hash.includes("/") || place.id === "settings") place.focus({ preventScroll: true });
});
document.addEventListener("visibilitychange", () => { if (!document.hidden) refresh(); });
setInterval(() => { if (!document.hidden) refresh(); }, 3000);
refresh();
