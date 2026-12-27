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

// Passkeys only work under a name, not a number.
if (location.hostname === "127.0.0.1") location.replace(`http://localhost:${location.port}/#${localStorage.getItem(KEY) ?? ""}`);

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
  if (answer.locked) lock();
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
  if (unlocked && performance.now() > unlocked.until) lock();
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
  $("lock").hidden = !unlocked;
  if (unlocked) $("lock").textContent = `Lock (${Math.ceil((unlocked.until - performance.now()) / 60000)} min)`;
  document.title = waiting() ? `(${waiting()}) Thisbe` : "Thisbe";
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
  draw("list", [minute, current, state.drafts, state.notes, state.tasks, state.refused_notes, state.last_sync, state.notes_repo], noteList);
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
    state.people.length === 0 && quiet("Connect with someone in Settings.")];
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
  const { sent, received } = state.tasks;
  return [
    waiting() > 0 && [h("h2", {}, "Waiting for your approval"),
      h("ul", { class: "rows waiting" }, [...received, ...sent].filter(needsYou).map(taskRow), state.drafts.map((item) => h("li", {},
        h("a", { href: `#draft/${item.id}`, id: `draft-${item.id}`, "aria-current": isOpen("draft", item.id) },
          h("b", {}, item.draft.content.title), byline(`Draft by ${item.draft.agent}`, ago(item.draft.written_at))))))],
    h("div", { class: "heading" }, h("h2", {}, "Notes"), h("a", { class: "button", href: "#write/new" }, "Write a note")),
    state.notes.length
      ? h("ul", { class: "rows" }, state.notes.map(noteRow))
      : quiet("There are no shared notes yet. Write one, or ask your agent to draft one."),
    state.refused_notes > 0 && quiet(`${state.refused_notes} not shown, because the author’s signature does not match.`),
    state.last_sync?.problem && state.notes_repo && h("p", { class: "error" }, `The notes repository could not be synced: ${state.last_sync.problem}`),
    taskList(),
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

// Tasks

const isWaiting = (task) => task.progress?.state === "waiting";
/** Whether the person still has to decide something about it. */
const needsYou = (task) => (task.from ? isWaiting(task) || (task.report && !task.report_shared && task.progress.state === "finished") : !task.sent);
const waiting = () => state.drafts.length + [...state.tasks.sent, ...state.tasks.received].filter(needsYou).length;

const reasons = {
  not_taken: "Doesn’t take tasks", declined: "Declined", expired: "Nobody started it in 7 days", stopped: "Stopped",
  too_long: "Took too long", failed: "Failed",
};

function progressOf(task) {
  const { progress } = task;
  if (!task.from && !task.sent) return "Draft";
  if (!progress) return "On its way";
  return { waiting: task.from ? "Waiting for you" : "Waiting for their approval", working: task.stopping ? "Stopping" : "Working", finished: "Finished", ended: reasons[progress.reason] }[progress.state];
}

const writerOf = (task) => (task.from
  ? task.approved ? `Approved by ${task.from}` : `Sent by ${task.from}’s agent alone`
  : task.agent === "you" ? "Written by you" : `Written by ${task.agent}`);

const taskRow = (task) => h("li", {}, h("a", { href: `#task/${task.id}`, "aria-current": isOpen("task", task.id) },
  h("b", {}, task.title),
  byline(task.from ? `Task from ${task.from}` : `Task for ${task.to}`,
    task.from && task.progress.state === "finished" && !task.report_shared && task.report ? "report to approve" : progressOf(task), ago(task.at))));

function taskList() {
  const others = [...state.tasks.received, ...state.tasks.sent].filter((task) => !needsYou(task)).sort((a, b) => b.at - a.at);
  return [h("div", { class: "heading later" }, h("h2", {}, "Tasks"),
    state.people.length > 0 && h("a", { class: "button", href: "#send/new" }, "Send a task")),
  others.length ? h("ul", { class: "rows" }, others.map(taskRow)) : quiet("Ask someone’s agent to do something in a project you share.")];
}

/** What tasks changed, once it has been asked for. */
const diffs = {};

function changesOf(task) {
  const shown = diffs[task.id];
  return [h("h2", {}, task.files.length === 1 ? "1 changed file" : `${task.files.length} changed files`),
    h("ul", { class: "files" }, task.files.map((file) => h("li", {}, file))),
    quiet("In the branch ", h("code", {}, task.branch), ". Nothing else in your project was touched. Read the changes before you run or merge them."),
    shown ? h("pre", { class: "diff", tabindex: 0 }, shown.split("\n").map((line) =>
      h("span", { class: /^\+(?!\+\+)/.test(line) ? "added" : /^-(?!--)/.test(line) ? "removed" : "" }, `${line}\n`)))
      : h("div", { class: "actions" }, button("Show the changes", async () => {
        diffs[task.id] = await act("task-diff", { id: task.id }).then(({ diff }) => diff, (error) => error.message);
        render();
      }))];
}

function taskPane(id) {
  const task = [...state.tasks.received, ...state.tasks.sent].find((one) => one.id === id);
  if (!task) return null;
  const proof = { id, seal: task.seal };
  const end = (label) => button(label, async () => { await act("end-task", { id }).catch(() => {}); refresh(); });
  const forget = (label) => button(label, async () => { await act("forget-task", { id }).catch(() => {}); go("notes"); refresh(); });
  const top = [h("h1", {}, task.title), byline(task.from ? `Task from ${task.from}` : `Task for ${task.to}`, task.project, progressOf(task), ago(task.at)),
    byline(writerOf(task), task.in_advance && "started because you allowed it in advance"),
    h("div", { class: "text exact" }, task.body), task.problem && h("p", { class: "error" }, sentence(task.problem))];
  const level = (name, value, title, text) => h("label", { class: "choice" }, h("input", { type: "radio", name, value, checked: !value }), h("span", {}, h("b", {}, title), h("br"), text));

  const make = () => {
    if (!task.from) {
      if (!task.sent) {
        return [top, h("p", {}, `Send exactly this to ${task.to}?`), quiet("Their agent, and the company that runs it, reads it. They decide whether it runs."),
          form([approval()], "Approve and send", async (given) => { await act("approve-task", { ...proof, ...given }); return undefined; }, forget("Delete draft"))];
      }
      const over = ["finished", "ended"].includes(task.progress?.state);
      return [top, task.report && [h("h2", {}, `Report from ${task.to}’s agent`), h("div", { class: "text" }, task.report)],
        task.progress?.state === "finished" && quiet(`The changes are in a branch on ${task.to}’s machine.`, !task.report && ` Their agent’s report comes once ${task.to} approves it.`),
        over && h("div", { class: "actions" }, forget("Delete"))];
    }
    if (isWaiting(task)) {
      return [top, form([h("h2", {}, "What may your agent do for this?"),
        level("full", "", "Read and change files", "Only in a separate copy of the project. No commands and no internet."),
        level("full", "yes", "Everything your own agent may do", "Only if you understand every part of the task. It could reach your other files."),
        quiet(`It starts Claude Code with your subscription, for at most ${state.tasks.minutes} minutes. ${task.from} sees that it started and ended.`),
        approval()], "Start it", async ({ full, ...given }) => { await act("accept-task", { ...proof, ...given, full: full === "yes" }); return undefined; }, end("Decline"))];
    }
    return [top, task.progress.state === "working" && h("div", { class: "actions" }, end("Stop it")),
      task.branch && changesOf(task),
      task.report && [h("h2", {}, "What your agent reported"), h("div", { class: "text exact" }, task.report),
        task.report_shared ? quiet(`${task.from} can read this.`)
          : task.report_blocked.length > 0 ? h("p", { class: "error" }, `This can’t be sent: ${task.report_blocked.join("; ")}`)
            : [quiet(`Only you can see it. You can also leave it at that: ${task.from} already knows how it ended.`),
              form([approval()], `Send the report to ${task.from}`, async (given) => { await act("approve-report", { ...proof, ...given }); return undefined; })]]];
  };
  return { from: [Math.floor(state.now / 60), task, state.tasks.minutes, diffs[id]], make };
}

function sendPane() {
  const values = unsaved["send/new"] ?? {};
  const choose = (name, label, options) => [h("label", { for: `field-${name}` }, label),
    h("select", { id: `field-${name}`, name }, options.map((option) => h("option", { selected: option === values[name] }, option)))];
  const people = state.people.map((person) => person.name);
  const projects = state.projects.map((project) => project.name);
  return {
    from: [people, projects],
    make: () => people.length === 0 || projects.length === 0
      ? [h("h1", {}, "Send a task"), h("p", {}, "Connect with someone and share a project first, in ", h("a", { href: "#settings" }, "Settings"), ".")]
      : [h("h1", {}, "Send a task"), form([
        choose("person", "To", people), choose("name", "Project", projects),
        ...field("title", "Title", { maxlength: 100, value: values.title }),
        h("label", { for: "field-text" }, "What should their agent do?"),
        h("textarea", { id: "field-text", name: "text", required: true, maxlength: 8000 }, values.text),
        quiet("It starts from their latest commit and can’t see your copy, so say everything it needs to know. Leave out private names, passwords and keys."),
      ], "Continue", async (written) => {
        const { id } = await act("draft-task", written);
        return () => { delete unsaved["send/new"]; go("task", id); };
      }, button("Cancel", () => { delete unsaved["send/new"]; go("notes"); }))],
  };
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
          form([approval()], "Approve and share", async (proof) => {
            await act("approve", { id, seal: item.seal, ...proof });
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
  task: taskPane, send: sendPane, person: personPane, note: notePane, draft: draftPane, history: historyPane,
  write: (id) => writePane("write", id), reply: (id) => writePane("reply", id), change: (id) => writePane("change", id),
};

$("pane").addEventListener("input", (event) => {
  const written = event.target.form?.elements;
  if (written?.text && current) unsaved[current.join("/")] = { name: written.name.value, person: written.person?.value, title: written.title.value, text: written.text.value };
});

// Approving

/** Set for 15 minutes after typing the password, if the person wants that. Only kept in this tab's memory. */
let unlocked = null;
const PREFER_UNLOCK = "thisbe-prefer-unlock";
/** Any fixed text works: a passkey mixes it with a secret of its own. */
const PURPOSE = new TextEncoder().encode("thisbe approval");
const canUsePasskeys = () => window.PublicKeyCredential !== undefined && location.hostname === "localhost";

function lock() {
  if (unlocked) act("lock", { unlocked: unlocked.token }).catch(() => {});
  unlocked = null;
  $("lock").hidden = true;
  for (const node of document.querySelectorAll(".approval")) node.fill();
}
$("lock").addEventListener("click", lock);
$("lock").title = "Ask for the password again from now on";

const toText = (bytes) => btoa(String.fromCharCode(...new Uint8Array(bytes))).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
const toBytes = (text) => Uint8Array.from(atob(text.replace(/-/g, "+").replace(/_/g, "/")), (char) => char.charCodeAt(0));
const toHex = (bytes) => Array.from(new Uint8Array(bytes), (byte) => byte.toString(16).padStart(2, "0")).join("");
const secretOf = (credential) => credential.getClientExtensionResults().prf?.results?.first;
const random = () => crypto.getRandomValues(new Uint8Array(32));

/** Asks for a touch of one of these passkeys, which gives the secret that the approval key is stored with. */
async function touch(ids) {
  const credential = await navigator.credentials.get({ publicKey: {
    challenge: random(), rpId: "localhost", userVerification: "required",
    allowCredentials: ids.map((id) => ({ type: "public-key", id: toBytes(id) })),
    extensions: { prf: { eval: { first: PURPOSE } } },
  } }).catch(stopped);
  const secret = secretOf(credential);
  if (!secret) throw new Error("This browser can’t use that fingerprint or security key here. Use the password.");
  return { passkey: toText(credential.rawId), secret: toHex(secret) };
}

function stopped(error) {
  throw new Error(error.name === "InvalidStateError" ? "That one is already added." : "Nothing was approved. The fingerprint or security key was not used.");
}

/** Adds a passkey. Some devices only give the secret when it is used, so that takes a second touch. */
async function addPasskey({ name, password }) {
  // Checked first, so that a typing mistake doesn't leave a useless passkey behind.
  await act("lock", { unlocked: (await act("unlock", { password })).token });
  const credential = await navigator.credentials.create({ publicKey: {
    challenge: random(), rp: { id: "localhost", name: "Thisbe" },
    user: { id: random(), name: `Thisbe (${state.person})`, displayName: `Thisbe (${state.person})` },
    pubKeyCredParams: [-7, -8, -257].map((alg) => ({ type: "public-key", alg })),
    excludeCredentials: state.passkeys.map((key) => ({ type: "public-key", id: toBytes(key.id) })),
    authenticatorSelection: { residentKey: "discouraged", userVerification: "required" },
    extensions: { prf: { eval: { first: PURPOSE } } },
  } }).catch(stopped);
  const { prf } = credential.getClientExtensionResults();
  if (!prf?.enabled) throw new Error("This browser or device doesn’t support what Thisbe needs. Another browser or a security key may. You can also stay unlocked for 15 minutes after typing the password.");
  const id = toText(credential.rawId);
  const secret = prf.results?.first ? toHex(prf.results.first) : (await touch([id])).secret;
  await act("add-passkey", { name, password, id, secret });
}

/** Counts password fields, because a draft and a dialog can both show one. */
let fields = 0;

/** How the person proves that it is them: unlocked, with a passkey, or by typing the password. */
function approval() {
  const node = h("div", { class: "approval" });
  let typing = false;
  node.fill = () => {
    const passkeys = state.passkeys.length > 0 && canUsePasskeys();
    const way = unlocked ? "unlocked" : passkeys && !typing ? "passkey" : "password";
    // Drawing it again would lose a password that is being typed.
    if (node.way === way) return;
    node.way = way;
    node.replaceChildren(...(way === "unlocked" ? [] : way === "passkey"
      ? [quiet("Confirm with your fingerprint or security key, or ", h("button", { type: "button", class: "link", onclick: () => {
        typing = true;
        node.fill();
        node.querySelector("input").focus();
      } }, "type the password"), ".")]
      : [...passwordField(`password-${++fields}`), h("label", { class: "check" },
        h("input", { type: "checkbox", checked: localStorage.getItem(PREFER_UNLOCK) !== null }), "Don’t ask again in this tab for 15 minutes")]));
  };
  /** What to send along as proof. */
  node.prove = async () => {
    if (node.way === "unlocked" && unlocked) return { unlocked: unlocked.token };
    if (node.way === "passkey") return touch(state.passkeys.map((key) => key.id));
    const [password, stay] = node.querySelectorAll("input");
    if (!stay?.checked) {
      localStorage.removeItem(PREFER_UNLOCK);
      return { password: password.value };
    }
    localStorage.setItem(PREFER_UNLOCK, "");
    const { token, seconds } = await act("unlock", { password: password.value });
    // A little early, so that the page never shows more time than there is.
    unlocked = { token, until: performance.now() + (seconds - 5) * 1000 };
    return { unlocked: token };
  };
  node.fill();
  return node;
}

// Forms

/** A form that stays open and says what is wrong if it doesn't work. */
function form(fields, label, submit, ...others) {
  const error = h("p", { class: "error", role: "alert" });
  const send = h("button", { class: "button main" }, label);
  return h("form", {
    onsubmit: async (event) => {
      event.preventDefault();
      const { elements } = event.target;
      const proof = event.target.querySelector(".approval");
      send.disabled = true;
      error.textContent = "";
      try {
        const values = Object.fromEntries(new FormData(event.target));
        for (const input of event.target.querySelectorAll("input[type=number]")) values[input.name] = input.valueAsNumber;
        if (proof) delete values.password;
        const next = await submit({ ...values, ...(await proof?.prove()) });
        if (elements.password) elements.password.value = "";
        await refresh();
        for (const node of document.querySelectorAll(".approval")) node.fill();
        next?.();
      } catch (reason) {
        error.textContent = reason.message;
        proof?.fill();
        if (elements.password) { elements.password.value = ""; elements.password.focus(); }
      } finally {
        send.disabled = false;
      }
    },
  }, fields, error, h("div", { class: "actions" }, send, others));
}

const field = (name, label, { id = `field-${name}`, ...options } = {}) => [
  h("label", { for: id }, label),
  h("input", { id, name, required: true, autocomplete: "off", ...options }),
];
const passwordField = (id) => field("password", "Approval password", { type: "password", id });


const cancel = () => button("Cancel", () => dialog.close());

function show(title, ...content) {
  dialog.replaceChildren(h("h2", { id: "dialog-title" }, title), ...content.flat(Infinity).filter(Boolean));
  if (!dialog.open) dialog.showModal();
}

function confirm(title, text, label, action, input, fields = []) {
  show(title, text && h("p", {}, text), form([...fields, approval()], label, async (values) => {
    await act(action, { ...input, ...values });
    return () => { dialog.close(); if (action === "remove-note") go("notes"); };
  }, cancel()));
}

dialog.setAttribute("aria-labelledby", "dialog-title");
// Nothing typed there is kept, and connecting with someone ends.
dialog.addEventListener("close", () => {
  dialog.replaceChildren();
  if (meeting) act("meeting-end", meeting).catch(() => {});
  meeting = null;
});

// Connecting with someone

/** The ticket of the connection that is being made in this tab. */
let meeting = null;

function connect(joining) {
  const shared = state.projects.map((project) => project.name).join(", ");
  show(joining ? "Use an invite" : "Invite someone",
    h("p", {}, `They will see what your agents do in every project you share${shared ? `: ${shared}` : ""}. Only connect with someone you trust.`),
    form([joining ? field("text", "The invite they sent you") : [], approval()], joining ? "Connect" : "Make an invite", async (values) => {
      const started = await act("meet", values);
      // The person may have closed the dialog meanwhile.
      if (!dialog.open) { act("meeting-end", started).catch(() => {}); return undefined; }
      meeting = started;
      return () => follow(started);
    }, cancel()));
}

const stages = {
  starting: () => ["Connecting…", [quiet("This can take a moment.")]],
  finishing: () => ["Almost done", [quiet("Waiting for the other person to compare the words too.")]],
  waiting: ({ invite }) => ["Send this invite to one person", [
    h("p", { class: "text exact" }, h("code", {}, `thisbe join ${invite}`)),
    h("p", {}, "They run it in a terminal, or paste it in their Thisbe page under Settings, “Use an invite”."),
    quiet("It works once, for 10 minutes, while this stays open."),
    h("div", { class: "actions" }, button("Copy", (event) => {
      navigator.clipboard.writeText(`thisbe join ${invite}`).then(() => { event.target.textContent = "Copied"; }, () => { event.target.textContent = "Select it to copy"; });
    }, "main"), cancel())]],
  compare: ({ name, words }) => [`Is this really ${name}?`, [
    h("p", {}, "Call them, or ask in person, and compare these words:"),
    h("p", { class: "words" }, words),
    h("p", {}, "If the words differ, someone may be in the middle."),
    h("div", { class: "actions" }, [[true, "They are the same", "main"], [false, "They differ"]].map(([same, label, kind]) =>
      button(label, () => act("meeting-answer", { ...meeting, same }).catch(() => {}), kind)))]],
  done: ({ name }) => [`Connected with ${name}`, [
    h("p", {}, "You now see what each other’s agents are doing in shared projects."),
    h("div", { class: "actions" }, button("Done", () => dialog.close(), "main"))]],
  failed: ({ error }) => ["Not connected", [
    h("p", { class: "error" }, sentence(error)), h("div", { class: "actions" }, button("Close", () => dialog.close()))]],
};

/** Shows how far it is until it ends or the dialog is closed. */
async function follow(ticket) {
  let last = "";
  while (meeting === ticket) {
    let now;
    try {
      now = await act("meeting", ticket);
    } catch (error) {
      now = { stage: "failed", error: error.message };
    }
    if (meeting !== ticket) return;
    if (now.stage !== last) {
      last = now.stage;
      show(...stages[now.stage](now));
      if (now.stage === "done") refresh();
      if (now.stage === "done" || now.stage === "failed") return;
    }
    await new Promise((resolve) => { setTimeout(resolve, 700); });
  }
}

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

const number = (name, label, value, max) => field(name, label, { type: "number", min: 0, max, value });

function taskSettings() {
  const { on, program, minutes, rules } = state.tasks;
  const people = state.people.map((person) => person.name);
  const turnOn = () => confirm(on ? "Change how tasks run" : "Take tasks from others",
    "People you are connected with can then send tasks for your agent. Each one waits for your approval, unless you allow someone in advance.",
    "Save", "set-tasks", {}, [
      ...field("name", "Claude Code’s program on this computer", { value: program ?? "", placeholder: "/home/you/.local/bin/claude" }),
      ...number("minutes", "Minutes that one task may take", minutes, 480)]);
  const allow = (rule) => confirm("Allow tasks in advance",
    "Tasks they send then start without asking you, and may only read and change files in their own copy. If someone broke into their machine, they could use this too. Put 0 for what you don’t want to allow.",
    "Allow", "allow-tasks", {}, [
      ["person", "Person", people, rule?.person], ["name", "Project", state.projects.map((project) => project.name), rule?.project],
    ].map(([name, label, options, now]) => [h("label", { for: `allow-${name}` }, label), h("select", { id: `allow-${name}`, name }, options.map((option) => h("option", { selected: option === now }, option)))]).concat([
      number("accept_per_day", "Their tasks that may start each day", rule?.accept?.per_day ?? 3, 100),
      number("accept_days", "For how many days from now", rule && !rule.accept ? 0 : 7, 365),
      number("send_per_day", "Tasks that your agents may send them each day without asking you", rule?.send_per_day ?? 0, 100)]));
  const days = (until) => Math.ceil((until - state.now) / 86400);
  const allowed = ({ accept, send_per_day: send }) => [
    accept && (days(accept.until) > 0 ? `${accept.per_day} of their tasks a day start alone, for ${days(accept.until)} more ${days(accept.until) === 1 ? "day" : "days"}` : "Permission to start tasks is over"),
    send && `your agents may send ${send} a day`].filter(Boolean).join(" · ");
  return [h("div", { class: "heading" }, h("h2", {}, "Tasks"), h("div", { class: "actions" },
    people.length > 0 && state.projects.length > 0 && button("Allow in advance", () => allow()), !on && button("Take tasks", turnOn))),
  h("ul", { class: "rows" }, h("li", {}, h("div", { class: "grow" }, h("b", {}, on ? "Taking tasks" : "Not taking tasks"),
    quiet(...(on ? ["With ", h("code", {}, program), `, up to ${minutes} minutes each.`] : ["Tasks from others are refused. You can still send some."]))),
  on && [button("Change", turnOn), button("Turn off", () => confirm("Stop taking tasks?", "A task that is running stops.", "Turn off", "set-tasks", { name: "" }))]),
  rules.filter((rule) => rule.person).map((rule) => h("li", {}, h("div", { class: "grow" }, h("b", {}, `${rule.person}, ${rule.project}`), quiet(allowed(rule))),
    button("Change", () => allow(rule)),
    button("Remove", () => confirm(`Stop allowing this for ${rule.person}?`, "Every task needs an approval again.", "Remove", "allow-tasks", { person: rule.person, name: rule.project })))))];
}

function settingsPage() {
  const list = (items, empty) => (items.length ? h("ul", { class: "rows" }, items) : quiet(empty));
  const row = (label, name, details, text, action) => h("li", {},
    h("div", { class: "grow" }, h("b", {}, name), details),
    button(label, () => confirm(`${label} “${name}”?`, text, label, action, { name })));
  const place = (title, now, action, value, text, placeholder) => h("li", {},
    h("div", { class: "grow" }, h("b", {}, title), quiet(now)),
    button("Change", () => confirm(title, text, "Save", action, {}, field("name", "Address", { value, placeholder, required: false }))));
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
      h("div", { class: "heading" }, h("h2", {}, "People"),
        h("div", { class: "actions" }, button("Use an invite", () => connect(true)), button("Invite someone", () => connect(false)))),
      list(state.people.map((person) => row("Remove", person.name, quiet("Machine ", h("code", {}, person.machine)),
        "You stop sharing with each other, and what they sent is deleted here. They keep what they already received.", "remove-person")),
        "You are not connected with anyone."),
      ),
    h("section", {},
      h("div", { class: "heading" }, h("h2", {}, "Private words"), button("Add a word", () => confirm("Add a private word",
        "A status or note that contains it is never sent.", "Add", "add-word", {}, field("name", "Word or name", { maxlength: 60 })))),
      list(state.words.map((word) => row("Remove", word, null, "It can be sent again.", "remove-word")),
        "Add names that should never be sent, such as clients or private projects.")),
    h("section", {}, taskSettings()),
    h("section", {},
      h("div", { class: "heading" }, h("h2", {}, "Approving"), h("div", { class: "actions" },
        canUsePasskeys() && button("Add a fingerprint or security key", () => show("Add a fingerprint or security key",
          h("p", {}, "You can then approve with a touch instead of the password. Your browser asks for it next."),
          form([...field("name", "Name", { maxlength: 40, placeholder: "My laptop" }), ...passwordField()], "Continue", async (values) => {
            await addPasskey(values);
            return () => dialog.close();
          }, cancel()))),
        button("Change the password", () => show("Change the approval password",
          h("p", {}, "It can’t be recovered if you forget it.", state.passkeys.length > 0 && " Your fingerprints and security keys have to be added again."),
          form([...field("password", "Current password", { type: "password" }), ...field("new_password", "New password, at least 12 characters", { type: "password", minlength: 12 }),
            ...field("again", "New password again", { type: "password" })], "Change", async ({ password, new_password, again }) => {
            if (new_password !== again) throw new Error("The new passwords don’t match.");
            await act("change-password", { password, new_password });
            return () => { lock(); dialog.close(); };
          }, cancel()))))),
      list(state.passkeys.map((key) => h("li", {}, h("div", { class: "grow" }, h("b", {}, key.name), quiet(`Added ${ago(key.added_at)}`)),
        button("Remove", () => confirm(`Remove “${key.name}”?`, "It can no longer approve anything here.", "Remove", "remove-passkey", { id: key.id })))),
        "You type the password to approve something.")),
    h("section", {},
      h("h2", {}, "Connection"),
      h("ul", { class: "rows" },
        place("Relay", state.relay ?? "iroh’s public relays", "set-relay", state.relay,
          "Used when two machines can’t reach each other directly. It can’t read what is sent. Leave it empty to use iroh’s public relays.", "https://relay.example.com"),
        place("Notes repository", state.notes_repo ?? "None. Notes only sync directly.", "set-repo", state.notes_repo,
          "A private git repository also syncs notes when a machine is off. Everyone who can open it, and the company that hosts it, can read them, and removed notes stay in its history. Leave it empty to stop using one.", "git@github.com:you/notes.git"))),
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
