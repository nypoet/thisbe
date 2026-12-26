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

const main = document.getElementById("main");
const problem = document.getElementById("problem");
const dialog = document.getElementById("dialog");
const KEY = "thisbe-key";
let state = null;
let shown = "";

// The sign-in link has the key after the #. It is kept for this browser and removed from the address.
if (/^#[0-9a-f]{64}$/.test(location.hash)) {
  localStorage.setItem(KEY, location.hash.slice(1));
  history.replaceState(null, "", "/#now");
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
    if (!state) main.replaceChildren();
    return;
  }
  render();
}

function render() {
  if (!state) return;
  const page = pages[location.hash.slice(1)] ? location.hash.slice(1) : "now";
  for (const link of document.querySelectorAll("nav a")) {
    if (link.hash === `#${page}`) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
  const waiting = document.getElementById("waiting");
  waiting.hidden = state.drafts.length === 0;
  waiting.textContent = state.drafts.length;
  waiting.setAttribute("aria-label", `${state.drafts.length} waiting for approval`);

  // Only what changed is drawn again, so that selected text and focus survive.
  const { now, ...rest } = state;
  const next = JSON.stringify([page, Math.floor(now / 60), rest]);
  if (next === shown) return;
  shown = next;
  const focused = document.activeElement?.closest("main") ? document.activeElement.id : null;
  main.replaceChildren(...pages[page]());
  if (focused) document.getElementById(focused)?.focus();
}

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

// Now

function sessionCard(session) {
  if (session.blocked) {
    return h("article", { class: "card held" },
      h("h3", {}, `${session.agent} is held back`),
      session.blocked.map((reason) => h("p", {}, reason)),
      quiet("Nothing about this session is sent until that is gone."));
  }
  const working = session.activity === "working";
  return h("article", { class: "card" },
    h("div", { class: "top" },
      h("span", { class: "quiet" }, session.agent, " on ", h("b", {}, session.project), session.branch && ` (${session.branch})`),
      h("span", { class: `state ${working ? "working" : ""}` }, working ? "Working" : "Waiting")),
    session.summary && h("p", { class: "summary" }, session.summary),
    session.files.length > 0 && h("ul", { class: "files", "aria-label": "Files being changed" },
      session.files.map((file) => h("li", {}, file)),
      session.more_files > 0 && h("li", {}, `and ${session.more_files} more`)),
    quiet(`Updated ${ago(session.updated_at)}`));
}

function nowPage() {
  const others = state.people.map((person) => h("div", { class: "group" },
    h("div", { class: "person" },
      h("span", { class: `dot ${person.online ? "on" : ""}` }),
      h("h3", {}, person.name),
      h("span", { class: "quiet" }, person.online ? "Online" : person.last_seen ? `Last seen ${ago(person.last_seen)}` : "Nothing received yet")),
    person.sessions.length ? person.sessions.map(sessionCard) : quiet("No agent is working on a shared project.")));
  return [h("div", { class: "wall" },
    h("section", {},
      h("h2", {}, "You"),
      state.mine.length ? state.mine.map(sessionCard) : quiet("None of your agents is working on a shared project."),
      state.hooks.filter((hook) => hook.problem).map((hook) => h("p", { class: "error" }, `${hook.agent}’s hooks fail: ${hook.problem}`))),
    h("div", { class: "bricks", "aria-hidden": "true" }),
    h("section", {},
      h("h2", {}, "Others"),
      others.length ? others : quiet("You are not connected with anyone. Run “thisbe invite” to connect.")))];
}

// Notes

function notesPage() {
  const waiting = state.drafts.length > 0 && h("section", {},
    h("h2", {}, "Waiting for your approval"),
    h("ul", { class: "rows waiting" }, state.drafts.map((item) => h("li", {},
      h("div", { class: "grow" },
        h("b", {}, item.draft.content.title),
        quiet(item.draft.content.project, ", draft by ", item.draft.agent, ", ", ago(item.draft.written_at))),
      button("Read and approve", () => showDraft(item), "main")))));
  const list = h("section", {},
    h("div", { class: "heading" }, h("h2", {}, "Notes"), button("Write a note", () => writeNote())),
    state.notes.length
      ? h("ul", { class: "rows" }, state.notes.map(noteRow))
      : quiet("There are no shared notes yet. Write one, or ask your agent to draft one."),
    state.refused_notes > 0 && quiet(`${state.refused_notes} not shown, because the author’s signature does not match.`),
    state.last_sync?.problem && state.notes_repo && h("p", { class: "error" }, `The notes repository could not be synced: ${state.last_sync.problem}`));
  return [waiting, list].filter(Boolean);
}

function noteRow(note) {
  const replies = state.notes.filter((other) => other.content.reply_to === note.id).length;
  const about = [note.author ?? "You", note.content.project, ago(note.written_at)];
  if (note.content.reply_to) about.push("a reply");
  if (replies) about.push(replies === 1 ? "1 reply" : `${replies} replies`);
  if (note.hidden) about.push("hidden from your agents");
  return h("li", {}, h("div", { class: "grow" },
    h("button", { type: "button", class: "title", id: `note-${note.id}`, onclick: () => showNote(note.id) }, note.content.title),
    quiet(about.join(" · ")),
    note.blocked.length > 0 && h("p", { class: "error" }, `Not being sent: ${note.blocked.join("; ")}`)));
}

// Dialogs

function open(title, ...content) {
  dialog.replaceChildren(h("h2", { id: "dialog-title" }, title), ...content.flat(Infinity).filter(Boolean));
  dialog.setAttribute("aria-labelledby", "dialog-title");
  if (!dialog.open) dialog.showModal();
  dialog.scrollTop = 0;
}

const closeButton = (text = "Close") => button(text, () => dialog.close(), "far");

/** A form that stays open and says what is wrong if it doesn't work. */
function form(fields, label, submit, ...others) {
  const error = h("p", { class: "error", role: "alert" });
  const send = h("button", { class: "button main" }, label);
  return h("form", {
    onsubmit: async (event) => {
      event.preventDefault();
      send.disabled = true;
      error.textContent = "";
      try {
        const values = Object.fromEntries(new FormData(event.target));
        const next = await submit(values);
        event.target.reset();
        await refresh();
        if (next) next();
        else dialog.close();
      } catch (reason) {
        error.textContent = reason.message;
        const password = event.target.elements.password;
        if (password) { password.value = ""; password.focus(); }
      } finally {
        send.disabled = false;
      }
    },
  }, fields, error, h("div", { class: "actions" }, send, others, closeButton("Cancel")));
}

const field = (name, label, options = {}) => [
  h("label", { for: `field-${name}` }, label),
  h("input", { id: `field-${name}`, name, required: true, autocomplete: "off", ...options }),
];
const passwordField = () => field("password", "Approval password", { type: "password" });

function about(content) {
  const answered = content.reply_to && findNote(content.reply_to);
  return quiet("Project: ", content.project, content.reply_to && `. Reply to: ${answered ? answered.content.title : "a note that is not here"}`);
}

function showDraft(item) {
  const { content, agent, replaces } = item.draft;
  const names = state.people.map((person) => person.name);
  open(content.title, about(content),
    quiet(`Draft by ${agent}${replaces ? ", a new version of your note" : ""}`),
    h("div", { class: "text" }, content.body),
    item.blocked.length > 0
      ? [h("p", { class: "error" }, `This can’t be sent: ${item.blocked.join("; ")}`),
        h("div", { class: "actions" }, discardButton(item), closeButton())]
      : [h("p", {}, names.length ? `Share exactly this with ${names.join(", ")}, and anyone you connect with later?` : "Share exactly this with everyone you connect with?"),
        quiet("Their agents, and the companies that run those, may read it."),
        form(passwordField(), "Approve and share", async ({ password }) => {
          await act("approve", { id: item.id, seal: item.seal, password });
        }, discardButton(item))]);
}

const discardButton = (item) => button("Delete draft", async () => {
  await act("discard", { id: item.id }).catch(() => {});
  dialog.close();
  refresh();
});

function showNote(id) {
  const note = findNote(id);
  if (!note) return dialog.close();
  const { content } = note;
  const replies = state.notes.filter((other) => other.content.reply_to === id);
  const mine = !note.author;
  open(content.title,
    quiet(`${note.author ?? "You"}, ${ago(note.written_at)}`), about(content),
    h("div", { class: "text" }, content.body),
    replies.length > 0 && [h("h3", {}, "Replies"), h("ul", { class: "rows" }, replies.map(noteRow))],
    h("div", { class: "actions" },
      button("Reply", () => writeNote({ reply_to: id, project: content.project, about: content.title })),
      mine && button("Change", () => writeNote({ replaces: id, project: content.project, title: content.title, text: content.body })),
      mine && button("History", () => showHistory(note)),
      mine && button("Remove", () => confirm("Remove this note?",
        "It disappears here and for others. People who already read it may have kept a copy, and older versions stay in the history.",
        "Remove", "remove-note", { id })),
      !mine && button(note.hidden ? "Show to my agents" : "Hide from my agents", async () => {
        await act(note.hidden ? "unhide" : "hide", { id }).catch(() => {});
        await refresh();
        showNote(id);
      }),
      closeButton()));
}

async function showHistory(note) {
  const { versions } = await act("history", { id: note.id }).catch(() => ({ versions: [] }));
  open(`History of “${note.content.title}”`,
    versions.length === 0 && quiet("No history was saved yet."),
    versions.reverse().map((version) => [
      h("h3", {}, `Version ${version.version}`), quiet(ago(version.written_at)),
      version.content && h("div", { class: "text" }, `${version.content.title}\n\n${version.content.body}`)]),
    h("div", { class: "actions" }, button("Back", () => showNote(note.id)), closeButton()));
}

function writeNote({ reply_to, replaces, project, title = "", text = "", about } = {}) {
  if (state.projects.length === 0) {
    return open("Write a note", h("p", {}, "Share a project first, on the Sharing page."), h("div", { class: "actions" }, closeButton()));
  }
  const names = project ? [project] : state.projects.map((item) => item.name);
  open(replaces ? "Change your note" : reply_to ? `Reply to “${about}”` : "Write a note",
    form([
      h("label", { for: "field-name" }, "Project"),
      h("select", { id: "field-name", name: "name" }, names.map((name) => h("option", {}, name))),
      ...field("title", "Title", { maxlength: 100, value: title }),
      h("label", { for: "field-text" }, "Text"),
      h("textarea", { id: "field-text", name: "text", required: true, maxlength: 8000 }, text),
      quiet("Leave out private names, passwords and keys. You see the final text once more before it is shared."),
    ], "Continue", async (values) => {
      const { id } = await act("draft", { ...values, reply_to, replaces });
      return () => {
        const item = state.drafts.find((draft) => draft.id === id);
        if (item) showDraft(item);
        else dialog.close();
      };
    }));
}

function confirm(title, text, label, action, input, fields = []) {
  open(title, text && h("p", {}, text),
    form([...fields, ...passwordField()], label, async (values) => { await act(action, { ...input, ...values }); }));
}

// Sharing

function sharingPage() {
  const list = (items, empty) => (items.length ? h("ul", { class: "rows" }, items) : quiet(empty));
  const row = (label, name, details, text, action) => h("li", {},
    h("div", { class: "grow" }, h("b", {}, name), details),
    button(label, () => confirm(`${label} “${name}”?`, text, label, action, { name })));
  return [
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

const pages = { now: nowPage, notes: notesPage, sharing: sharingPage };
window.addEventListener("hashchange", () => { render(); main.focus({ preventScroll: true }); scrollTo(0, 0); });
document.addEventListener("visibilitychange", () => { if (!document.hidden) refresh(); });
setInterval(() => { if (!document.hidden) refresh(); }, 3000);
refresh();
