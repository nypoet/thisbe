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
const signIn = /^#([0-9a-f]{64})(\/settings)?$/.exec(location.hash);
if (signIn) {
  localStorage.setItem(KEY, signIn[1]);
  history.replaceState(null, "", signIn[2] ? "/#settings" : "/#notes");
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
  if (dialog.open) dialog.querySelector('[data-model-picker]')?.refreshModels();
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
  $("nav").hidden = Boolean(state.new);
  $("welcome").hidden = !state.new;
  if (state.new) return draw("welcome", [], welcomePage);
  // It has the new password in it.
  $("welcome").replaceChildren();
  const { now, ...rest } = state;
  const minute = Math.floor(now / 60);
  const settings = /^#settings(\/|$)/.test(location.hash);
  $("home").hidden = settings;
  $("settings").hidden = !settings;
  for (const link of document.querySelectorAll("#nav a")) {
    if (link.hash.startsWith("#settings") === settings) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
  $("lock").hidden = !unlocked;
  if (unlocked) $("lock").textContent = `Lock (${Math.ceil((unlocked.until - performance.now()) / 60000)} min)`;
  $("computer").textContent = state.computer ? `on ${state.computer}` : "";
  document.title = `${waiting() ? `(${waiting()}) ` : ""}Thisbe${state.computer ? ` · ${state.computer}` : ""}`;
  if (settings) {
    const [, page, name] = location.hash.split("/");
    $("settings").classList.toggle("chosen", Boolean(page));
    if (page === "models") lookForConnections();
    return draw("settings", [page, name, rest, connections], () => settingsPage(page, name));
  }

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
  draw("people", [minute, current, state.people, state.suggested, state.mine, state.hooks, state.theirs], peopleList);
  draw("list", [minute, current, state.drafts, state.notes, state.tasks, state.refused_notes, state.last_sync, state.notes_repo], noteList);
  draw("pane", [current, pane ? pane.from : null], () => [back(), closeButton(), pane ? pane.make() : nothing(chosen)]);
}

const isReady = () => state.projects.length > 0 && state.people.length > 0;
const first = () => (!isReady() ? ["start", "here"] : state.drafts.length ? ["draft", state.drafts[0].id] : state.notes.length ? ["note", state.notes[0].id] : null);
const go = (...to) => { location.hash = to.join("/"); };
const back = () => h("a", { class: "back", href: "#notes" }, "‹ All notes");
const closeButton = () => h("button", { type: "button", class: "close", "aria-label": "Close", title: "Close", onclick: () => {
  localStorage.setItem(CLOSED, "");
  if (location.hash === "#notes") render();
  else go("notes");
  $("list").focus({ preventScroll: true });
} }, "×");

// Starting

/** Keeps this tab unlocked, after the password was typed. */
function stayUnlocked({ token, seconds }) {
  // A little early, so that the page never shows more time than there is.
  unlocked = { token, until: performance.now() + (seconds - 5) * 1000 };
}

function welcomePage() {
  return [h("h1", {}, "Welcome to Thisbe"),
    h("p", {}, "See what your agents and a friend’s agents are working on, and let them share notes and tasks."),
    form([
      ...field("name", "Your name, as others will see it", { maxlength: 40 }),
      ...field("new_password", "Choose a password, at least 12 characters", { type: "password", minlength: 12, autocomplete: "new-password" }),
      ...field("again", "The same password again", { type: "password", autocomplete: "new-password" }),
      quiet("You need it when you connect with someone or change what is shared. It keeps your agents from doing that themselves. It can’t be recovered."),
    ], "Continue", async ({ name, new_password, again }) => {
      if (new_password !== again) throw new Error("The passwords don’t match.");
      stayUnlocked(await act("set-up", { name, new_password }));
      return () => go("notes");
    }, button("I use Thisbe on another computer", joinAsNew))];
}

/** Sets this computer up like another one of the same person. */
function joinAsNew() {
  show("Set up like your other computer",
    h("p", {}, "This computer gets the same name and password, and connects with the people you know. On your other computer, open Settings, “People and computers”, and click “Add a computer”."),
    quiet("Sharing models, and sending notes and tasks without asking, stay off here until you allow them."),
    form([...field("text", "The invite from your other computer"),
      ...field("computer", "What to call this computer", { placeholder: "laptop", maxlength: 30 })], "Connect", (values) => startMeeting(values, "set-up-like"), cancel()));
}

/** What adding Thisbe to an agent did, or what went wrong. */
const added = {};

/** The agents found on this computer, and how to add any other one. */
const agentList = () => h("ul", { class: "rows" },
  state.agents.map((agent) => h("li", {}, h("div", { class: "grow" }, h("b", {}, agent.name),
    quiet(added[agent.id] ?? (agent.added ? "Added. Sessions that were already open need a restart." : "Found on this computer. Adding Thisbe changes its settings."))),
  agent.added ? h("span", { class: "working" }, "Added") : button("Add", async () => {
    added[agent.id] = await act("connect-agent", { id: agent.id }).then(({ changes }) => changes.filter((text) => text.startsWith("Could not")).join(" ") || undefined, (error) => error.message);
    refresh();
  }))),
  h("li", {}, h("div", { class: "grow" }, h("b", {}, state.agents.length ? "Any other agent" : "Any agent"),
    quiet("It has to support MCP. Add this as an MCP server in its settings: ", h("code", {}, state.mcp_command)))));

/** The first steps, until something is shared with someone. */
function startPane() {
  if (isReady()) return null;
  const step = (done, title, text, ...actions) => h("li", { class: done ? "done" : "" }, h("b", {}, title), done && h("span", { class: "working" }, "Done"),
    quiet(text), actions.length > 0 && h("div", { class: "actions" }, actions));
  const { projects, agents, people } = state;
  return {
    from: [projects, agents, people.length, state.suggestion, added],
    make: () => [h("h1", {}, "Getting started"), h("ol", { class: "steps" },
      step(projects.length > 0, "Add a project", projects.length ? projects.map((project) => project.name).join(", ") : "Nothing outside the projects you choose is ever sent.",
        button(projects.length ? "Add another" : "Choose a project", shareProject, projects.length ? "" : "main")),
      step(agents.some((agent) => agent.added), "Add Thisbe to your agents", "They can then read and write notes, and work on tasks. Use whichever agents you like.", agentList()),
      step(people.length > 0, "Connect with someone", people.length ? people.map((person) => person.name).join(", ") : "One of you makes an invite and sends it. The other one uses it.",
        button("Invite someone", () => connect(false), projects.length ? "main" : ""), button("Use an invite", () => connect(true))))],
  };
}

const SEES = [["nothing", "Nothing"], ["tasks", "Only tasks"], ["everything", "Everything"]];
const inWords = (sees) => SEES.find(([id]) => id === sees)[1];
/** What someone gets of a project. */
const seesOf = (project, person) => state.projects.find(({ name }) => name === project)?.sees[person] ?? "nothing";
const projectsFor = (person) => state.projects.map(({ name }) => name).filter((name) => seesOf(name, person) !== "nothing");

/** What each person gets of a project, and what agents may do with their work. */
const whoFields = (project) => [
  state.people.length > 0 && h("fieldset", {}, h("legend", {}, "Who gets what"), state.people.map(({ name, mine }, index) => [
    h("label", { for: `sees-${index}` }, name, mine && " (your computer)"),
    h("select", { id: `sees-${index}`, name: `sees/${name}` }, SEES.map(([value, label]) => h("option", { value, selected: value === (project?.sees[name] ?? (mine ? "everything" : "nothing")) }, label)))]),
  h("ul", { class: "quiet" }, h("li", {}, h("b", {}, "Nothing"), ": they don’t learn that the project exists."),
    h("li", {}, h("b", {}, "Only tasks"), ": you can send each other tasks and reports. They don’t see what your agents do, or your notes."),
    h("li", {}, h("b", {}, "Everything"), ": also a summary of what your agents do, the branch, the names of changed files, and your notes."))),
  tick("merge", "My agents may merge what others did for me, if every check passes", Boolean(project?.merge)),
  quiet("Otherwise they ask you each time. They still ask about risky changes, such as sign-in, databases, new dependencies or large deletions. Thisbe tells agents this rule but can’t stop one that ignores it. Protect the main branch on GitHub for that.")];

const chooseWho = (project) => confirm(`Who gets what of ${project.name}`, null, "Save", "set-project", { name: project.name }, [
  ...whoFields(project), quiet("With “Nothing”, tasks they haven’t started are taken back, and what you allowed them for this project ends. What they already received stays with them.")]);

const renameProject = ({ name }) => confirm(`Rename ${name}`, "Only the name here changes. What you allowed, notes and tasks stay, and others keep the name they use.", "Rename", "rename-project", { name }, [
  ...field("title", "New name", { maxlength: 40, value: name }),
  quiet("People who get something of this project can also see its earlier names. Anyone whose Thisbe is older than yours has to use the new name too.")]);

/** Projects of other people that could be one here, but nobody said so yet. */
const toLink = () => state.theirs.filter((one) => !one.mine && !one.chosen && (one.suggested || !isMine(one.person)));

/** Asks which project here is this one of someone else's. */
const linkProject = (one) => confirm(`Which of your projects is “${one.name}”?`, `${one.person} calls it that. Choose only the same project, because notes and tasks are then shared between the two.`, "Save", "link-project", { person: one.person, id: one.id }, [
  h("label", { for: "link-name" }, "Your project"),
  h("select", { id: "link-name", name: "name" }, h("option", { value: "" }, "None of mine"),
    state.projects.map(({ name }) => h("option", { value: name, selected: name === (one.mine ?? one.suggested) }, name))),
  quiet(`This doesn’t change what ${one.person} gets. You choose that for each of your projects.`)]);

const theirProjects = () => {
  const all = state.theirs.filter((one) => one.chosen || one.mine !== one.name);
  return all.length > 0 && h("section", {}, h("h2", {}, "Projects of others"),
    quiet("Everyone can use their own names. Projects with the same name belong together by themselves, so only the others are listed here."),
    rows(all.map((one) => row(`${one.name}, from ${one.person}`,
      quiet(one.mine ? `Your ${one.mine}${seesOf(one.mine, one.person) === "nothing" ? `. ${one.person} gets nothing of it yet` : ""}` : one.chosen ? "None of yours" : one.suggested ? `Probably your ${one.suggested}` : "Is it one of yours?"),
      button(one.mine || one.chosen ? "Change" : "Choose", () => linkProject(one), toLink().includes(one) ? "main" : "")))));
};

function shareProject() {
  const folder = state.suggestion ?? "";
  confirm("Add a project", null, "Add", "add-project", {}, [
      ...field("name", "Name that others see", { maxlength: 40, value: folder.split(/[\\/]/).pop() }),
      quiet("You can call it what you like. If others call it something else, Thisbe asks which one is which."),
      ...field("folder", "Folder on this computer, the top of its git repository", { value: folder, placeholder: "/home/you/code/project" }), ...whoFields()]);
}

// Sharing freely

/** Who gets notes about this project without asking. */
const freeFor = (project) => state.tasks.rules.filter((rule) => rule.share && rule.person && rule.project === project && seesOf(project, rule.person) === "everything").map((rule) => rule.person);
const tick = (name, label, checked, value) => h("label", { class: "check" }, h("input", { type: "checkbox", name, checked, value }), label);
const FREE = "Your agents’ notes, tasks and reports go to them at once, without you reading them first. Passwords, keys and your private words are still held back, but other private things could slip through.";
/** Whether tasks from this person that were allowed in advance start in the background. */
const startAlone = (name) => Boolean(state.tasks.on && state.tasks.background?.[isMine(name) ? "limited" : "for_others"]);
const starts = (person) => (startAlone(person) ? isMine(person) ? STARTS : `${STARTS} ${WITH_KEY}` : WHEN_ASKED) + (state.tasks.on ? "" : " This only matters once you take tasks, in Settings, “Agents and tasks”.");
const WHEN_ASKED = "An agent you have open in the project then takes them, before you have read them: by itself if “Agents here work on their own” is on for the project in Settings, “Agents and tasks”, and otherwise once you tell it to. It asks you what it always asks you. If you let it do everything without asking, their tasks can do everything too.";
const STARTS = "Their agents’ tasks then start in the background. They can only read and change files in a separate copy of the project and have no internet, so they can’t merge or publish anything. If someone broke into their computer, they could start such tasks too.";
const WITH_KEY = "They use your API key and never your subscription, so each one costs you money.";

const rulesFor = (person) => state.tasks.rules.filter((rule) => rule.person === person);
/** Shared projects that nothing was allowed for yet. */
const notYetFree = (person) => projectsFor(person).filter((name) => !rulesFor(person).some((rule) => rule.project === name));

function shareFreely(person, rule, project) {
  const projects = project ? [project] : notYetFree(person);
  confirm(`Share freely with ${person}`, null, "Save", "allow-tasks", { person }, [
    h("label", { for: "free-name" }, "Project"),
    h("select", { id: "free-name", name: "name" }, (rule ? [rule.project] : projects).map((name) => h("option", {}, name))),
    tick("share", "Send without asking me", rule ? rule.share : true), quiet(FREE, seesOf(rule?.project ?? projects[0], person) === "tasks" && " Here that is only tasks and reports, because they get no notes."),
    number("send_per_day", "Most tasks to send in a day (0 = no limit)", rule?.send_per_day ?? state.tasks.send_per_day, 100),
    tick("accept", "Allow their tasks without asking me", Boolean(rule?.accept)), quiet(starts(person)),
    number("accept_per_day", "Most of their tasks to allow in a day (0 = no limit)", rule?.accept?.per_day ?? state.tasks.accept_per_day, 100),
    quiet("Without a limit, agents that keep sending each other tasks don’t stop by themselves.")]);
}

function describeRule({ person, share, accept, send_per_day: send }) {
  const over = accept?.until && accept.until < state.now;
  return [share && "Your agents share without asking", send !== null && (send ? `up to ${send} tasks a day` : "no limit on tasks"),
    accept && !over && (accept.per_day ? `up to ${accept.per_day} of their tasks a day` : "all their tasks") + (startAlone(person) ? " start alone" : " need no approval, but wait for an open agent"), over && "Permission to start tasks is over"].filter(Boolean).join(" · ");
}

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
        h("span", { class: "who" }, h("b", {}, person.name), person.mine && h("span", { class: "quiet" }, "yours"),
          held ? h("span", { class: "error" }, "Problem") : working && h("span", { class: "working" }, "Working")),
        h("span", { class: "quiet what" }, text)));
    })),
    state.people.length === 0 && quiet("Connect with someone in Settings."),
    state.suggested.length > 0 && h("p", { class: "quiet" }, h("a", { href: "#settings/people" }, state.suggested.length === 1 ? "A computer is waiting to be connected" : `${state.suggested.length} computers are waiting to be connected`)),
    toLink().length > 0 && h("p", { class: "quiet" }, h("a", { href: "#settings/projects" }, `Which of your projects is “${toLink()[0].name}” from ${toLink()[0].person}?`))];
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
      you ? quiet("People you give everything of a project see this.") : h("p", {}, personLink(person.name, `What ${person.name} may do`)),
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
      ? openTopics().map(topicRows)
      : quiet("There are no shared notes yet. Write one, or ask your agent to draft one."),
    summaries().length > 0 && h("p", {}, h("a", { href: "#closed/topics" }, `Closed topics (${summaries().length})`)),
    state.refused_notes > 0 && quiet(`${state.refused_notes} not shown, because the author’s signature does not match.`),
    state.last_sync?.problem && state.notes_repo && h("p", { class: "error" }, `The notes repository could not be synced: ${state.last_sync.problem}`),
    taskList(),
  ];
}

/** Notes that sum up a closed topic, unless a later one closed them too. */
const summaries = () => state.notes.filter((note) => note.content.closes?.length && !note.closed_by && !note.reopened);

/** The open notes by topic, with the newest first and those without a topic at the end. */
function openTopics() {
  const open = state.notes.filter((note) => !note.closed_by && !(note.content.closes?.length && !note.reopened));
  const groups = Map.groupBy(open, ({ topic, content }) => JSON.stringify([content.project, topic?.toLowerCase() ?? null]));
  return [...groups.values()].sort((a, b) => !a[0].topic - !b[0].topic);
}

const QUIET_DAYS = 14;

function topicRows(notes, _, all) {
  const [{ topic, content }] = notes;
  const rows = h("ul", { class: "rows" }, notes.map(noteRow));
  // Without any topics it is just a list.
  if (!topic && all.length === 1) return notes.length > 4 ? [rows, closeLink("Sort old notes away", content.project, "")] : rows;
  const old = topic && state.now - notes[0].written_at > QUIET_DAYS * 86400;
  return [h("div", { class: "heading topic" }, h("h3", {}, topic ?? "Without a topic"), closeLink("Close", content.project, topic ?? "")),
    old && quiet("Nothing new for two weeks. Is it done?"), rows];
}

const closeLink = (label, project, topic) => h("a", { class: "button", href: `#close/${encodeURIComponent(JSON.stringify([project, topic]))}` }, label);

/** Writes the summary that closes a topic. */
function closePane(place) {
  let project, topic;
  try { [project, topic] = JSON.parse(decodeURIComponent(place)); } catch { return null; }
  const open = state.notes.filter((note) => !note.closed_by && note.content.project === project);
  const inTopic = (note) => topic !== "" && note.topic?.toLowerCase() === topic.toLowerCase();
  const values = unsaved[`close/${place}`] ?? { topic, closes: open.filter(inTopic).map((note) => note.id) };
  const choices = open.filter((note) => inTopic(note) || !note.topic);
  if (choices.length === 0) return null;
  return {
    from: [choices.map((note) => note.id)],
    make: () => [h("h1", {}, topic ? `Close “${topic}”` : "Close old notes"),
      h("p", {}, "Write down what was decided, what was done and what is left. The notes you tick move to “Closed topics” for everyone who gets your summary. Nothing is deleted."),
      quiet("Your agent can do this too: ask it to close the topic."),
      form([field("topic", "Topic", { maxlength: 60, value: values.topic }),
        h("label", { for: "field-text" }, "Summary"),
        h("textarea", { id: "field-text", name: "text", required: true, maxlength: 8000 }, values.text),
        h("fieldset", {}, h("legend", {}, "Notes to close"), choices.map((note) => tick("closes", `${note.content.title} (${note.author ?? "You"})`, values.closes.includes(note.id), note.id)))],
      "Continue", async (written) => {
        if (!written.closes?.length) throw new Error("Choose at least one note.");
        const answer = await act("draft", { ...written, name: project, title: `Closed: ${written.topic.trim()}` });
        return () => { delete unsaved[`close/${place}`]; go("draft", answer.id); };
      }, button("Cancel", () => { delete unsaved[`close/${place}`]; go("notes"); }))],
  };
}

const closedPane = (what) => (what === "tasks" ? {
  from: [Math.floor(state.now / 60), allTasks()],
  make: () => [h("h1", {}, "Finished tasks"), quiet("Also those that were declined, taken back or too old. They are deleted after a while."),
    h("ul", { class: "rows" }, allTasks().filter(isOver).map(taskRow))],
} : {
  from: [Math.floor(state.now / 60), summaries()],
  make: () => [h("h1", {}, "Closed topics"), quiet("Your agents only see these summaries, unless they search."),
    h("ul", { class: "rows" }, summaries().map(noteRow))],
});

/** The notes that a summary closes. */
const closedNotes = (content) => (content.closes ?? []).map(findNote)
  .filter((note, index) => note && (!content.close_versions || content.close_versions[index] === note.version));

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
/** Until the other computer answers, it may still start there. */
const isTakenBack = (task) => task.withdrawn && (!task.progress || isWaiting(task));
const isOver = (task) => isTakenBack(task) || ["finished", "ended"].includes(task.progress?.state);
/** Whether the person still has to decide something about it. */
const needsYou = (task) => !task.on && (task.from ? (isWaiting(task) && ["approval", "limit"].includes(task.waits_for)) || (task.report && !task.report_shared && task.progress.state === "finished") : !task.sent);
const waiting = () => state.drafts.length + [...state.tasks.sent, ...state.tasks.received].filter(needsYou).length;

const reasons = {
  not_taken: "Doesn’t take tasks", declined: "Declined", expired: "Nobody started it in 7 days", stopped: "Stopped",
  withdrawn: "Taken back", too_long: "Took too long", failed: "Failed",
};

const WAITS_HERE = { agent: "Allowed, waits for an open agent", limit: "Waiting for you, because today’s limit is reached", turn: "Starts soon" };
const WAITS_THERE = { approval: "Waiting for their approval", agent: "Allowed, waits for an agent they have open", limit: "Waiting, because their limit for today is reached", turn: "Starts soon" };

function progressOf(task) {
  const { progress } = task;
  if (!task.from && !task.sent) return task.on ? "Draft, waiting for your approval" : "Draft";
  if (isTakenBack(task)) return reasons.withdrawn;
  if (!progress) return "On its way";
  return { waiting: (task.from ? WAITS_HERE : WAITS_THERE)[task.waits_for] ?? (task.from ? "Waiting for you" : "Waiting for them"), working: task.stopping ? "Stopping" : "Working", finished: "Finished", ended: reasons[progress.reason] }[progress.state];
}

const writerOf = (task) => (task.from
  ? task.approved ? `Approved by ${task.from}` : `Sent freely, not checked by ${task.from}`
  : task.agent === "you" ? "Written by you" : `Written by ${task.agent}`);

const taskRow = (task) => h("li", {}, h("a", { href: `#task/${task.id}`, "aria-current": isOpen("task", task.id) },
  h("b", {}, task.title),
  byline(task.from ? `Task from ${task.from}` : `Task for ${task.to}`,
    task.from && task.progress.state === "finished" && !task.report_shared && task.report ? "report to approve" : progressOf(task), ago(task.at), task.on && `on ${task.on}`)));

const allTasks = () => [...state.tasks.received, ...state.tasks.sent, ...state.tasks.elsewhere].filter((task) => !needsYou(task)).sort((a, b) => b.at - a.at);

function taskList() {
  const all = allTasks();
  const others = all.filter((task) => !isOver(task));
  return [h("div", { class: "heading later" }, h("h2", {}, "Tasks"),
    state.people.length > 0 && h("a", { class: "button", href: "#send/new" }, "Send a task")),
  others.length ? h("ul", { class: "rows" }, others.map(taskRow)) : quiet(all.length ? "None are going on." : "Ask someone’s agent to do something in a project you share."),
  all.length > others.length && h("p", {}, h("a", { href: "#closed/tasks" }, `Finished tasks (${all.length - others.length})`))];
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

const tellAgent = (...more) => [h("p", {}, "Open your agent in this project and tell it:"),
  h("p", { class: "text exact" }, "Work on the next Thisbe task."),
  quiet("Agents can also take the tasks you allowed by themselves: turn that on in Settings, “Agents and tasks”. They get the text above, work in your own copy of the project, and report when it is done. ", ...more)];

function taskPane(id) {
  const task = [...state.tasks.received, ...state.tasks.sent, ...state.tasks.elsewhere].find((one) => one.id === id);
  if (!task) return null;
  if (task.on) {
    return { from: [Math.floor(state.now / 60), task], make: () => [h("h1", {}, task.title),
      byline(task.from ? `Task from ${task.from}` : `Task for ${task.to}`, task.project, progressOf(task), ago(task.at)), byline(writerOf(task)),
      h("p", {}, "This task is on your computer ", h("b", {}, task.on), ". To approve, stop or delete it, or to see what it changed, open Thisbe there."),
      h("div", { class: "text exact" }, task.body),
      task.report && [h("h2", {}, task.from ? "What your agent reported" : `Report from ${task.to}’s agent`), h("div", { class: "text exact" }, task.report)]] };
  }
  const proof = { id, seal: task.seal };
  const canSend = !task.from && state.tasks.rules.some((rule) => rule.person === task.to && rule.project === task.project && rule.send_per_day !== null);
  const end = (label) => button(label, async () => { await act("end-task", { id }).catch(() => {}); refresh(); });
  const forget = (label) => button(label, async () => { await act("forget-task", { id }).catch(() => {}); go("notes"); refresh(); });
  const top = [h("h1", {}, task.title), byline(task.from ? `Task from ${task.from}` : `Task for ${task.to}`, task.project, progressOf(task), ago(task.at)),
    byline(writerOf(task), task.in_advance && "started because you allowed it in advance"),
    h("div", { class: "text exact" }, task.body), task.problem && h("p", { class: "error" }, sentence(task.problem))];
  const level = (value, title, text, checked) => h("label", { class: "choice" }, h("input", { type: "radio", name: "level", value, checked }), h("span", {}, h("b", {}, title), h("br"), text));

  const make = () => {
    if (!task.from) {
      if (!task.sent) {
        return [top, h("p", {}, `Send exactly this to ${task.to}?`), quiet("Their agent, and the company that runs it, reads it. They decide whether it runs."),
          canSend ? form([], "Send", async () => { await act("send-task", proof); return undefined; }, forget("Delete draft"))
            : form([approval()], "Approve and send", async (given) => { await act("approve-task", { ...proof, ...given }); return undefined; }, forget("Delete draft"))];
      }
      const over = ["finished", "ended"].includes(task.progress?.state);
      const early = !task.progress || isWaiting(task);
      return [top, task.report && [h("h2", {}, `Report from ${task.to}’s agent`), h("div", { class: "text" }, task.report)],
        task.progress?.state === "finished" && quiet(`The changes are in a branch on ${task.to}’s machine.`, !task.report && ` Their agent’s report comes once ${task.to} approves it.`),
        early && (task.withdrawn ? quiet(`If ${task.to}’s computer is off or has an older Thisbe, they can still start it.`)
          : h("div", { class: "actions" }, button("Take back", async () => { await act("withdraw-task", { id }).catch(() => {}); refresh(); }))),
        over && h("div", { class: "actions" }, forget("Delete"))];
    }
    if (isWaiting(task)) {
      const { background } = state.tasks;
      const limited = startAlone(task.from);
      const needsKey = background?.limited && !limited;
      const allowed = state.tasks.on && !limited && state.tasks.rules.some((rule) => rule.person === task.from && rule.project === task.project && rule.accept);
      if (allowed) return [top, tellAgent("You allowed this in advance, up to a number each day."), h("div", { class: "actions" }, end("Decline"))];
      if (!state.tasks.on) return [top, h("p", {}, "Turn on taking tasks in ", h("a", { href: "#settings/agents" }, "Settings"), " to start it."), h("div", { class: "actions" }, end("Decline"))];
      return [top, form([h("h2", {}, "What may your agent do for this?"),
        level("session", "Work on it while I watch", "In a session you have open, with any agent that Thisbe is added to. It asks you what it always asks you.", !limited),
        limited && level("edit", `Let ${background.name} read and change files in the background`, "Only in a separate copy of the project, and without internet.", true),
        needsKey && quiet(`${background.name} can’t work on this in the background, because that needs an API key. You can add one in Settings, “Agents and tasks”.`),
        background && isMine(task.from) && level("full", `Let ${background.name} do everything it may do, in the background`, "Only if you understand every part of the task. It could reach your other files."),
        background && (limited || isMine(task.from)) && quiet(`In the background, it takes at most ${state.tasks.minutes} minutes.`),
        quiet(`${task.from} sees when it started and ended.`),
        approval()], "Start it", async (given) => { await act("accept-task", { ...proof, ...given }); return undefined; }, end("Decline"))];
    }
    return [top, task.progress.state === "working" && task.in_session && tellAgent(),
      task.progress.state === "working" && h("div", { class: "actions" }, end("Stop it")),
      task.branch && changesOf(task),
      task.report && [h("h2", {}, "What your agent reported"), h("div", { class: "text exact" }, task.report),
        task.report_shared ? quiet(`${task.from} can read this.`)
          : task.report_blocked.length > 0 ? h("p", { class: "error" }, `This can’t be sent: ${task.report_blocked.join("; ")}`)
            : [quiet(`Only you can see it. You can also leave it at that: ${task.from} already knows how it ended.`),
              form([approval()], `Send the report to ${task.from}`, async (given) => { await act("approve-report", { ...proof, ...given }); return undefined; })]]];
  };
  return { from: [Math.floor(state.now / 60), task, canSend, state.tasks.minutes, state.tasks.on, state.tasks.background, state.tasks.rules, diffs[id]], make };
}

function sendPane() {
  const values = unsaved["send/new"] ?? {};
  const choose = (name, label, options) => [h("label", { for: `field-${name}` }, label),
    h("select", { id: `field-${name}`, name }, options.map((option) => h("option", { selected: option === values[name] }, option)))];
  const people = state.people.map((person) => person.name);
  const projects = state.projects.filter(({ sees }) => Object.values(sees).some((one) => one !== "nothing")).map((project) => project.name);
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
  const free = freeFor(content.project);
  return {
    from: [Math.floor(state.now / 60), note, free, replies, content.reply_to && findNote(content.reply_to), closedNotes(content)],
    make: () => [h("h1", {}, content.title),
      byline(note.author ?? "You", content.project, ago(note.written_at), !note.approved && (mine ? "shared freely" : `shared freely, not checked by ${note.author}`)), answerTo(content),
      note.topic && quiet(`Topic: ${note.topic}`),
      note.closed_by && findNote(note.closed_by) && h("p", { class: "quiet" }, "Summed up in ", h("a", { href: `#note/${note.closed_by}` }, findNote(note.closed_by).content.title)),
      h("div", { class: "text" }, content.body),
      mine && !note.approved && quiet(free.length ? `Only ${free.join(", ")} can read it.` : "It is no longer sent to anyone. Those who have it keep it."),
      h("div", { class: "actions" },
        button("Reply", () => go("reply", id)),
        mine && button("Change", () => go("change", id)),
        mine && note.approved && button("History", () => go("history", id)),
        mine && !note.approved && button("Remove", async () => { await act("remove-free-note", { id }).catch(() => {}); go("notes"); refresh(); }),
        mine && note.approved && button("Remove", () => confirm("Remove this note?",
          "It disappears here and for others. People who already read it may have kept a copy, and older versions stay in the history.",
          "Remove", "remove-note", { id })),
        !mine && button(note.hidden ? "Show to my agents" : "Hide from my agents", async () => {
          await act(note.hidden ? "unhide" : "hide", { id }).catch(() => {});
          refresh();
        }),
        content.closes?.length > 0 && button(note.reopened ? "Close the topic again" : "Open the topic again", async () => {
          await act("reopen-topic", { id, on: !note.reopened }).catch(() => {});
          refresh();
        })),
      note.reopened && quiet("You opened this topic again on this computer."),
      closedNotes(content).length > 0 && [h("h2", {}, "Notes it sums up"), h("ul", { class: "rows" }, closedNotes(content).map(noteRow))],
      replies.length > 0 && [h("h2", {}, "Replies"), h("ul", { class: "rows" }, replies.map(noteRow))]],
  };
}

function draftPane(id) {
  const item = state.drafts.find((draft) => draft.id === id);
  if (!item) return null;
  const { content, agent, replaces } = item.draft;
  const names = state.people.map((person) => person.name).filter((name) => seesOf(content.project, name) === "everything");
  const later = `anyone who later gets everything of ${content.project}`;
  // What was approved once can only be changed with an approval.
  const free = replaces && findNote(replaces)?.approved ? [] : freeFor(content.project);
  const everyone = names.length > 0 && names.every((name) => free.includes(name));
  const approve = () => form([approval()], "Approve and share", async (proof) => {
    await act("approve", { id, seal: item.seal, ...proof });
    return () => go("notes");
  }, free.length > 0 ? [] : discard);
  const discard = button("Delete draft", async () => {
    await act("discard", { id }).catch(() => {});
    go("notes");
    refresh();
  });
  return {
    from: [item, names, free, closedNotes(content)],
    make: () => [h("h1", {}, content.title),
      byline(`Draft by ${agent}`, content.project, content.topic && `topic: ${content.topic}`, replaces && "a new version of your note"), answerTo(content),
      closedNotes(content).length > 0 && [h("p", {}, "These notes move to “Closed topics” for everyone who gets this:"), h("ul", {}, closedNotes(content).map((note) => h("li", {}, note.content.title)))],
      content.closes?.length > closedNotes(content).length && quiet("Some notes have changed or disappeared since this draft. Newer versions stay open."),
      h("div", { class: "text exact" }, content.body),
      item.blocked.length > 0
        ? [h("p", { class: "error" }, `This can’t be sent: ${item.blocked.join("; ")}`), h("div", { class: "actions" }, discard)]
        : free.length > 0 ? [h("p", {}, `Share this with ${free.join(", ")}?`),
          form([], "Share", async () => { await act("share-draft", { id, seal: item.seal }); return () => go("notes"); }, discard),
          !everyone && [h("h2", {}, "Or share it with everyone"), quiet(`Also ${names.filter((name) => !free.includes(name)).join(", ")}, and ${later}.`), approve()]]
          : [h("p", {}, names.length ? `Share exactly this with ${names.join(", ")}, and ${later}?` : `Nobody gets notes about ${content.project} yet. Approve it for ${later}?`),
          quiet("Their agents, and the companies that run those, may read it."),
          approve(), names.length > 0 && quiet("Want to be asked less? Open the person in ", h("a", { href: "#settings/people" }, "Settings"), " and choose what can be sent without asking.")]],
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
  const values = unsaved[place] ?? (kind === "change" ? { title: note.content.title, text: note.content.body, topic: note.content.topic ?? "" } : {});
  const title = kind === "write" ? "Write a note" : kind === "reply" ? `Reply to “${note.content.title}”` : "Change your note";
  return {
    from: [names],
    make: () => names.length === 0
      ? [h("h1", {}, title), h("p", {}, "Add a project first, in ", h("a", { href: "#settings" }, "Settings"), ".")]
      : [h("h1", {}, title), form([
        h("label", { for: "field-name" }, "Project"),
        h("select", { id: "field-name", name: "name" }, names.map((name) => h("option", { selected: name === values.name }, name))),
        ...field("title", "Title", { maxlength: 100, value: values.title }),
        kind !== "reply" && [field("topic", "Topic, such as a feature, issue or milestone (optional)", { maxlength: 60, required: false, list: "topics", value: values.topic }),
          h("datalist", { id: "topics" }, [...new Set(state.notes.map((note) => note.topic).filter(Boolean))].map((name) => h("option", { value: name })))],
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
  start: startPane, task: taskPane, send: sendPane, person: personPane, note: notePane, draft: draftPane, history: historyPane, close: closePane, closed: closedPane,
  write: (id) => writePane("write", id), reply: (id) => writePane("reply", id), change: (id) => writePane("change", id),
};

$("pane").addEventListener("input", (event) => {
  const written = event.target.form?.elements;
  if (written?.text && current) unsaved[current.join("/")] = { name: written.name?.value, person: written.person?.value, title: written.title?.value, text: written.text.value, topic: written.topic?.value,
    closes: [...event.currentTarget.querySelectorAll("input[name=closes]:checked")].map((input) => input.value) };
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
    stayUnlocked(await act("unlock", { password: password.value }));
    return { unlocked: unlocked.token };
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
        const data = new FormData(event.target);
        const values = Object.fromEntries(data);
        for (const input of event.target.querySelectorAll("input[type=checkbox][name]")) {
          values[input.name] = input.hasAttribute("value") ? data.getAll(input.name) : input.checked;
        }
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

let connections = null;
let lookedAt = -Infinity;

function confirm(title, text, label, action, input, fields = []) {
  show(title, text && h("p", {}, text), form([...fields, approval()], label, async ({ from, to, ...values }) => {
    // Empty number fields are not a number.
    const hours = Number.isNaN(from ?? NaN) && Number.isNaN(to ?? NaN) ? null : [from, to];
    if (hours?.some((hour) => Number.isNaN(hour ?? NaN))) throw new Error("Fill in both hours, or neither.");
    const sees = Object.fromEntries(Object.entries(values).filter(([key]) => key.startsWith("sees/")).map(([key, value]) => [key.slice(5), value]));
    await act(action, { ...input, ...values, sees, hours });
    if (action === "remove-direct") { lookedAt = -Infinity; await lookForConnections(); }
    return () => { dialog.close(); if (action === "remove-note") go("notes"); };
  }, cancel()));
}

dialog.setAttribute("aria-labelledby", "dialog-title");
// Nothing typed there is kept, and connecting with someone ends.
dialog.addEventListener("close", () => {
  dialog.replaceChildren();
  if (meeting) act("meeting-end", meeting).catch(() => {});
  meeting = null;
  typed = null;
});

// Connecting with someone

/** The ticket of the connection that is being made in this tab. */
let meeting = null;
/** The password typed for a new computer, until it is set up. */
let typed = null;

/** Connects with someone, or with another computer of the person here. */
function connectOwn(joining) {
  show(joining ? "Connect this computer to your others" : "Add a computer of yours",
    h("p", {}, joining ? "Make the invite on your other computer, under Settings, “Add a computer”." : "Install Thisbe on the other computer and run it. You then use the invite there."),
    quiet("Your computers tell each other who you are connected with. Those people learn the names of your computers, and connect to a new one after approving it once."),
    form([joining ? field("text", "The invite from your other computer") : [],
      field("computer", "What to call this computer", { value: state.computer ?? "", placeholder: "laptop", maxlength: 30 }),
      approval()], joining ? "Connect" : "Make an invite", startMeeting, cancel()));
}

async function startMeeting(values, action = "meet") {
  const started = await act(action, values);
  // The person may have closed the dialog meanwhile.
  if (!dialog.open) { act("meeting-end", started).catch(() => {}); return undefined; }
  meeting = started;
  return () => follow(started);
}

/** Connects computers that a connected one vouches for. */
function acceptComputers(suggested) {
  const mine = suggested[0].mine;
  show("Connect these computers?",
    h("p", {}, `${mine ? "They get everything of your projects, unless you choose less in Settings, “Projects”." : suggested[0].via_mine ? "They get nothing of your projects on this computer until you choose that in Settings, “Projects”." : `They get the same of each project as ${suggested[0].via}.`} You allow anything more for each computer.`),
    form([h("fieldset", {}, h("legend", {}, "Computers"), suggested.map((one) => [
      tick("free", one.name, true, one.id), quiet(`${one.via_mine ? `Known from your ${one.via}` : `${one.via} says it is theirs`} · Machine ${one.id.slice(0, 10)}`)])),
    quiet("They have to accept this computer too."), approval()], "Connect", async (values) => {
      if (!values.free?.length) throw new Error("Choose a computer.");
      await act("accept-computers", values);
      return () => { dialog.close(); refresh(); };
    }, cancel()));
}

function connect(joining) {
  show(joining ? "Use an invite" : "Invite someone",
    h("p", {}, "At first they get nothing of your projects. You choose that afterwards for each one, in Settings, “Projects”. Only connect with someone you trust."),
    form([joining ? field("text", "The invite they sent you") : [],
      state.projects.length > 0 && h("fieldset", {}, h("legend", {}, "Or share these freely from the start"), quiet("They then get everything of what you tick. ", FREE),
        state.projects.map((project) => tick("free", project.name, false, project.name)),
        tick("accept", "Also allow their tasks for these projects without asking me"), quiet(starts()),
        quiet("You can change this later in Settings.")),
      approval()], joining ? "Connect" : "Make an invite", startMeeting, cancel()));
}

const stages = {
  starting: () => ["Connecting…", [quiet("This can take a moment.")]],
  finishing: () => ["Almost done", [quiet("Waiting for the other side to compare the words too.")]],
  waiting: ({ invite }) => [invite.startsWith("thisbeown") ? "Use this invite on your other computer" : "Send this invite to one person", [
    h("p", { class: "text exact" }, h("code", {}, invite.startsWith("thisbeown") ? invite : `thisbe join ${invite}`)),
    h("p", {}, invite.startsWith("thisbeown") ? "Run Thisbe there, click “I use Thisbe on another computer” and paste it. If Thisbe is already set up there, paste it under Settings, “Your computers”, “Use an invite”."
      : "They run it in a terminal, or paste it in their Thisbe page under Settings, “Use an invite”."),
    quiet("It works once, for 10 minutes, while this stays open."),
    h("div", { class: "actions" }, button("Copy", (event) => {
      navigator.clipboard.writeText(invite.startsWith("thisbeown") ? invite : `thisbe join ${invite}`).then(() => { event.target.textContent = "Copied"; }, () => { event.target.textContent = "Select it to copy"; });
    }, "main"), cancel())]],
  compare: ({ name, words, own }) => [own ? `Is this really your ${name}?` : `Is this really ${name}?`, [
    h("p", {}, own ? "Look at your other computer and compare these words:" : "Call them, or ask in person, and compare these words:"),
    h("p", { class: "words" }, words),
    h("p", {}, "If the words differ, someone may be in the middle."),
    h("div", { class: "actions" }, [[true, "They are the same", "main"], [false, "They differ"]].map(([same, label, kind]) =>
      button(label, () => act("meeting-answer", { ...meeting, same }).catch(() => {}), kind)))]],
  password: ({ name, tries }) => [`Type the password of your ${name}`, [
    h("p", {}, "From now on it is also the password of this computer."),
    tries > 0 && h("p", { class: "error", role: "alert" }, "That was not the right password."),
    form(field("new_password", "Approval password", { type: "password" }), "Set up this computer", async ({ new_password }) => {
      typed = new_password;
      await act("meeting-password", { ...meeting, new_password });
    }, cancel())]],
  done: ({ name }) => [`Connected with ${name}`, [
    h("p", {}, state.people.find((person) => person.name === name)?.mine ? "Your computers now show each other the projects that both have." : `Now choose what ${name} gets of each project. They do the same for you.`),
    h("div", { class: "actions" }, button("Done", () => { dialog.close(); location.hash = "#settings/projects"; }, "main"))]],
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
    // The same step can come again, after a wrong password.
    if (JSON.stringify(now) !== last) {
      last = JSON.stringify(now);
      show(...stages[now.stage](now));
      if (now.stage === "done") {
        // They just typed it, and the next steps need it too.
        if (typed) await act("unlock", { password: typed }).then(stayUnlocked, () => {});
        typed = null;
        refresh();
      }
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

/** Whether open agents look for work themselves, for each project. */
function aloneSettings() {
  const { on, alone, idle_hours, rules, agents } = state.tasks;
  const called = (id) => agents.find((agent) => agent.id === id)?.name ?? id;
  const hours = (count) => (count === 1 ? "1 hour" : `${count} hours`);
  return rows(state.projects.map(({ name }) => {
    const now = alone.find(({ project }) => project === name);
    const choices = now?.lead && !agents.some(({ id }) => id === now.lead) ? [...agents, { id: now.lead, name: now.lead }] : agents;
    const change = () => confirm(`Agents in ${name} work on their own`,
      `Agents you open in ${name} check notes, take the tasks you allowed and wait for more, without you telling them each time. You can walk away.`,
      now ? "Save" : "Turn on", "set-alone", { name, on: true }, [
        quiet("They follow their usual rules. If an agent may do everything without asking, so can those tasks. If it has to ask you something, it waits for you. Codex, for example, asks before it sends its first report. If you are fine with that, choose “Allow and don’t ask me again” before you leave."),
        h("label", { for: "lead" }, "Which agent"),
        h("select", { id: "lead", name: "lead" }, [{ id: "", name: "Any. The first one that waits" }, ...choices].map(({ id, name }) => h("option", { value: id, selected: (now?.lead ?? "") === id }, name))),
        quiet("If you choose one, the others only help it, or work when you ask them. An agent is listed here once it was open with Thisbe’s tools."),
        !on && quiet("This also turns on taking tasks from others."),
        ...field("idle_hours", "Stop waiting after this many hours without work", { type: "number", min: 1, max: 72, value: now?.idle_hours ?? idle_hours }),
        quiet("Waiting itself is free, but to keep waiting an agent takes a small step now and then: Claude Code about 2 an hour, Codex about 15. Each task uses your agent as usual.")]);
    const from = rules.filter((rule) => rule.project === name && rule.accept && rule.person).map(({ person }) => person);
    return row(name, quiet(now ? `On, ${now.lead ? `only ${called(now.lead)}` : "for any agent"}. ${now.lead ? "It stops" : "They stop"} after ${hours(now.idle_hours)} without work. ` : "Off. They take tasks when you ask them to.",
      now && (from.length ? `Tasks from ${from.join(", ")} start without asking you.` : "Each task still waits for your approval. To change that, open a person under “People and computers”.")),
    button(now ? "Change" : "Turn on", change),
    now && button("Turn off", () => confirm(`Agents in ${name} no longer work on their own?`, "One that waits now is told to stop.", "Turn off", "set-alone", { name, on: false })));
  }), "Add a project first.");
}

function taskSettings() {
  const { on, background, minutes, workers } = state.tasks;
  const take = () => confirm("Take tasks from others?",
    "People you are connected with can then send tasks for your agent. Each one waits for your approval, unless you chose otherwise for someone. Any agent that Thisbe is added to can work on them in a session you have open.",
    "Take tasks", "set-tasks", { on: true });
  const choose = () => {
    const command = h("div", {}, field("name", "Its command", { value: background?.id === "other" ? background.command : "", placeholder: "some-agent --print {task}" }),
      quiet("As you would type it to give the agent one task without questions. {task} is where the task goes. Without it, the agent gets the task as standard input."));
    const select = h("select", { id: "worker", name: "id", onchange: () => fit() },
      [...workers, { id: "other", name: "Another agent" }].map(({ id, name }) => h("option", { value: id, selected: background?.id === id }, name)));
    const kept = () => background?.key && background.id === select.value;
    const keyText = quiet();
    const key = h("div", {}, field("key", "API key, only for tasks from other people", { type: "password", required: false }), keyText);
    const noKey = quiet("With this agent, tasks from other people wait until you have an agent open. Thisbe can’t check here that it would use an API key and keep to its limits.");
    const fit = () => {
      command.hidden = select.value !== "other";
      command.querySelector("input").disabled = command.hidden;
      const forOthers = Boolean(workers.find(({ id }) => id === select.value)?.for_others);
      [key.hidden, noKey.hidden] = [!forOthers, forOthers];
      key.querySelector("input").disabled = key.hidden;
      keyText.textContent = `${kept() ? "Leave this empty to keep the key you gave." : "Without one, tasks from other people wait until you have an agent open."} A subscription is only for the person who has it, so Thisbe never uses yours for them. Before each such task the agent has to confirm that it uses this key. The vendor charges you for it. It is kept in a file on this computer that only your account can read.`;
    };
    fit();
    confirm("Work in the background", "Thisbe then starts this agent for a task when you say so, in a separate copy of the project, and you don’t have to watch. For tasks from your own computers, it uses the agent the way you are signed in there.",
      "Save", "set-background", {}, [h("label", { for: "worker" }, "Agent"), select, command, key, noKey,
        number("minutes", "Most minutes for one task", minutes, 480)]);
  };
  const limits = background && (background.for_others ? "For tasks from other people it uses your API key." : "It only works on tasks from your own computers. Those from other people wait until you have an agent open.");
  return h("ul", { class: "rows" },
    h("li", {}, h("div", { class: "grow" }, h("b", {}, on ? "Taking tasks" : "Not taking tasks"),
      quiet(on ? "Any agent you have open can work on them. Tell it “Work on the next Thisbe task”, or let agents work on their own below." : "Tasks from others are refused. You can still send some.")),
    on ? button("Turn off", () => confirm("Stop taking tasks?", "A task that is running stops.", "Turn off", "set-tasks", { on: false })) : button("Take tasks", take)),
    on && h("li", {}, h("div", { class: "grow" }, h("b", {}, "In the background"),
      quiet(background ? `${background.name}, up to ${minutes} minutes for each task. ${limits}` : "Off. Thisbe can also start an agent for you, so that you don’t have to watch.")),
    button(background ? "Change" : "Choose an agent", choose),
    background && button("Turn off", () => confirm("Stop working in the background?", "A task that is running stops.", "Turn off", "set-background", { id: "" }))));
}

// Models

/** Offers and permissions for one person, by project. */
const byProject = (person, all) => Map.groupBy(all.filter((one) => one.person === person), (one) => one.project);
/** What the server calls projects that aren't shared, whose names stay on this computer. */
const PRIVATE = "*";
/** And every project, shared or not. Only between computers of the same person. */
const ANY = "**";
const projectName = (name, whose) => (name === PRIVATE ? `Other projects, which ${whose}` : name === ANY ? "All its projects" : name);
const plural = (count, one, more) => (count === 1 ? `1 ${one}` : `${count} ${more}`);

// Keep the existing inputs (including edits, focus and password) across discovery updates.
// An absent saved grant remains removable. A new model always requires a choice.
/** `picked` are ticked when they show up first. */
function modelPicker(title, saved, discover, picked = saved, none = "No models found.") {
  const choices = h("div");
  const info = h("p", { role: "status" });
  const retry = button("Refresh models", () => picker.refreshModels(true));
  const picker = h("fieldset", { "data-model-picker": true }, h("legend", {}, title), choices, info, retry);
  const inputs = new Map();
  function add(name) {
    const row = tick("models", name, picked.includes(name), name);
    row.append(h("span"));
    choices.append(row);
    inputs.set(name, row);
  }
  saved.forEach(add);
  info.textContent = "Checking available models…";
  let next = 0;
  picker.refreshModels = async (force = false) => {
    if (retry.disabled || (!force && performance.now() < next)) return;
    retry.disabled = true;
    try {
      const found = await discover();
      if (!picker.isConnected || !dialog.open) return;
      const names = [...new Set([...saved, ...found.keys()])].sort();
      for (const [name, row] of inputs) {
        if (saved.includes(name) || found.has(name)) continue;
        row.remove();
        inputs.delete(name);
      }
      for (const name of names) {
        if (!inputs.has(name)) add(name);
        const status = found.has(name) ? found.get(name) : "unavailable";
        const label = inputs.get(name).lastElementChild;
        const text = status ? ` (${status})` : "";
        if (label.textContent !== text) label.textContent = text;
      }
      info.textContent = names.length ? "" : `${none} This list refreshes automatically.`;
    } catch (error) {
      info.textContent = sentence(error.message) + " Showing last known choices.";
    } finally {
      retry.disabled = false;
      next = performance.now() + 10000;
    }
  };
  return picker;
}

function lendModels(person, rule, project) {
  const title = rule ? `${person} and your models` : `Let ${person} use your models`;
  const picker = modelPicker("Models", rule?.models ?? [], async () => {
    const { models } = await act("find-models");
    return new Map(models.map((name) => [name, null]));
  }, undefined, `This computer has no models to share. To use ${person}’s models instead, close this and look for “${person}’s models”.`);
  const taken = byProject(person, state.models.lend);
  const projects = rule || project ? [rule?.project ?? project] : [...projectsFor(person), PRIVATE].filter((name) => !taken.has(name));
  confirm(title, "Their agents’ requests then run on this computer without asking you. Requests from your own computers go first.", "Save", "lend-models", { person }, [
    h("label", { for: "lend-name" }, "Project"),
    h("select", { id: "lend-name", name: "name" }, projects.map((name) => h("option", { value: name }, projectName(name, isMine(person) ? "aren’t shared between these computers" : "they don’t share with me")))),
    projects.includes(ANY) && quiet(`This is for every project on ${person}, shared or not, also ones you add later. It is only for ${person}, and never for people you share a project with. It replaces what you allowed ${person} before.`),
    projects.includes(PRIVATE) && quiet(`This allows anything else ${isMine(person) ? "you work on there" : `${person} works on`}. Shared projects need their own permission. You see which model is used and how often, but not for what.`),
    !projects.includes(ANY) && !projects.includes(PRIVATE) && quiet(`It counts for the project on ${isMine(person) ? person : `${person}’s computer`}, whichever folder it is in there.`),
    picker,
    number("per_day", "Most requests in a day (0 = no limit)", rule?.per_day ?? state.models.per_day, 100000),
    h("div", { class: "pair" }, ["from", "to"].map((name, index) => h("div", {}, field(name, index ? "Until hour" : "Only from hour",
      { type: "number", min: 0, max: 23, required: false, value: rule?.hours?.[index] ?? undefined, placeholder: "any" })))),
    quiet("For example from 22 until 7. Leave both empty for the whole day."),
    quiet(`Only models on this computer are listed. ${person} sees their names. Thisbe and Murmur don’t save what is asked, but while a model works on it, someone with this computer could read it.`)]);
  picker.refreshModels();
}

/** Without a project, it is for private ones that don't use this person's models yet. */
function borrowModels(person, project, offers, rule, early) {
  const picker = modelPicker("Murmur may choose these by itself", rule?.auto ?? [], () => {
    const current = early ? offers : offersOf(person, offers[0].project);
    return new Map(current.map((item) => [item.model, item.online === false ? "offline" : STATES[item.state]]));
  }, rule ? rule.auto : offers.map(({ model }) => model));
  const mine = isMine(person);
  const any = project === ANY;
  // It may use the models already, and Thisbe only has to know the folder.
  const adding = !project && Boolean(borrowedFor(person, ANY));
  const known = project || adding ? [] : hiddenFrom(person).filter((name) => !state.models.borrow.some((one) => one.person === person && one.project === name));
  const another = !project && [
    field("name", "Name that only you see", { maxlength: 40, required: !known.length }),
    field("folder", "Folder on this computer, the top of its git repository", { placeholder: "/home/you/code/project", required: !known.length })];
  confirm(adding ? `Add a folder for ${person}’s models` : `Use ${person}’s models for ${any ? "all projects here" : project ?? "other projects"}`, `Text and code from ${adding ? "it" : project && !any ? "this project" : any ? "every project in Thisbe on this computer, also ones you add later," : "these projects"} may then go to ${mine ? person : `${person}’s computers`}.`, "Save", "borrow-models", { person, on: true, ...(project && { name: project }) }, [
    early && h("p", {}, `${person} hasn’t allowed this yet. Nothing is sent until they do, and then it works without asking you again.`),
    !project && [
      known.length > 0 && h("fieldset", {}, h("legend", {}, "Your projects"), known.map((name) => tick("projects", name, false, name))),
      known.length > 0 ? h("details", {}, h("summary", {}, "Add another project"), another) : another,
      !mine && quiet(`${person} isn’t told the name, and sees nothing else of the project. Don’t choose one with work that nobody else may read.`)],
    !adding && [picker, quiet("The others are only used when you or your agent names them. You always see whose computer was used.")],
    quiet(mine ? "Passwords, keys and your private words are held back." : `Passwords, keys and your private words are held back, but other private things could slip through. Thisbe doesn’t save the text there, but ${person} could read it while a model works on it.`)]);
  if (!adding) picker.refreshModels();
}

const today = (count) => plural(count, "request today", "requests today");
const details = (...parts) => quiet(parts.filter(Boolean).join(" · "));
const row = (title, about, ...actions) => h("li", {}, h("div", { class: "grow" }, h("b", {}, title), about), actions);
const rows = (items, empty) => (items.length ? h("ul", { class: "rows" }, items) : quiet(empty));
const personLink = (name, text = name) => h("a", { href: `#settings/person/${encodeURIComponent(name)}` }, text);

const lentFor = (person, project) => state.models.lend.find((one) => one.person === person && one.project === project);
const borrowedFor = (person, project) => state.models.borrow.find((one) => one.person === person && one.project === project);

/** What someone may use of yours for a project. */
function lentRow(person, project) {
  const rule = state.models.lend.find((one) => one.person === person && one.project === project);
  const title = `${isMine(person) ? "This computer’s" : "Your"} models for ${person}`;
  const others = project !== PRIVATE && project !== ANY && lentFor(person, PRIVATE);
  if (!rule) return row(title, quiet(others ? `Allowed for other projects, but not for ${project}.` : "Not allowed."), button("Allow", () => lendModels(person, null, project)));
  return row(title, details(rule.models.join(", "), rule.per_day ? `up to ${plural(rule.per_day, "request", "requests")} a day` : "no daily limit",
    rule.hours && `from ${rule.hours[0]}:00 until ${rule.hours[1]}:00`, today(rule.today)),
  button("Change", () => lendModels(person, rule)),
  button("Stop", () => confirm(`Stop sharing models with ${person}?`, "A request that is running ends at once.", "Stop", "lend-models", { person, name: project, models: [] })));
}

const STATES = { ready: null, paused: "paused", unavailable: "not available now" };
const offersOf = (person, project) => state.models.offers.filter((one) => one.person === person && (one.project === project || one.project === ANY));
const isMine = (person) => state.people.some(({ name, mine }) => name === person && mine);
const isPrivate = (project) => state.models.private.some(({ name }) => name === project);
/** Projects that someone doesn’t learn about. They can still use that person’s models. */
const hiddenFrom = (person) => [...state.models.private.map(({ name }) => name), ...state.projects.map(({ name }) => name).filter((name) => seesOf(name, person) === "nothing")];

/** What you use of someone's for a project. */
function borrowedRow(person, project, title = `${person}’s models for you`) {
  const list = offersOf(person, hiddenFrom(person).includes(project) ? PRIVATE : project);
  const rule = state.models.borrow.find((one) => one.person === person && one.project === project);
  const names = list.map(({ model, state: now, online }) => {
    const why = online === false ? "offline" : STATES[now];
    return why ? `${model} (${why})` : model;
  }).join(", ");
  const missing = `${offersOf(person, PRIVATE).length ? `${person} allows this for other projects, but not for ${project}` : `${person} hasn’t allowed this`}. ${
    isMine(person) ? `On ${person}, open Settings, “People and computers”, ${state.computer ?? "this computer"}, and click “Allow”${project === ANY ? "" : ` under ${project}`}.` : `They can allow it in their Thisbe.`}`;
  return row(title, details(names ? (rule ? names : `Not turned on. Offered: ${names}`) : rule ? `Turned on here. ${missing}` : missing, rule && today(rule.today)),
    list.length > 0 && button(rule ? "Change" : "Turn on", () => borrowModels(person, project, list, rule), rule ? "" : "main"),
    rule && button("Stop", () => confirm(`Stop using ${person}’s models?`, `A request that is running ends at once.${project === ANY || isPrivate(project) ? " Folders that aren’t shared and use nobody else’s models are taken off the list." : ""}`, "Stop", "borrow-models", { person, name: project, on: false })));
}

/** One permission for everything, between computers of the same person. */
function ownModels(person) {
  const lent = lentFor(person, ANY);
  const used = borrowedFor(person, ANY);
  const offered = offersOf(person, ANY);
  const { private: hidden, borrow } = state.models;
  const folders = hidden.filter(({ name }) => !borrow.some((one) => one.project === name));
  return h("section", {}, h("h2", {}, "Models for all projects"),
    quiet(`Between ${state.computer ?? "this computer"} and ${person} only, for shared projects and all others. People you share a project with get nothing from this.`),
    h("ul", { class: "rows" },
      lent ? lentRow(person, ANY) : row(`This computer’s models for ${person}`, quiet("Not allowed for all projects."), button("Allow for all projects", () => lendModels(person, null, ANY))),
      used || offered.length ? borrowedRow(person, ANY) : row(`${person}’s models for this computer`,
        quiet(`Not allowed for all projects. On ${person}, open Settings, “People and computers”, ${state.computer ?? "this computer"}, and click “Allow for all projects”.`)),
      used && row("Folders that aren’t shared", quiet(hidden.length ? `${hidden.map(({ name }) => name).join(", ")}. ` : "", "Thisbe has to know a folder before it can use models. Shared projects are known already."),
        button("Add a folder", () => borrowModels(person, null, offered.length ? offered : used.auto.map((model) => ({ model })), null)),
        folders.length > 0 && button("Remove one", () => confirm("Remove a folder", "It can then no longer use models.", "Remove", "borrow-models", { person, on: false }, [
          h("label", { for: "folder-name" }, "Folder"), h("select", { id: "folder-name", name: "name" }, folders.map(({ name }) => h("option", {}, name)))])))));
}

/** Everything that is allowed between you and one person. */
function personSettings(name) {
  const person = state.people.find((one) => one.name === name);
  if (!person) return [h("h1", {}, "Not connected"), quiet("You are not connected with this person any more.")];
  const { borrow } = state.models;
  const forPrivate = offersOf(name, PRIVATE);
  // Projects can be chosen before the owner allows it. Nothing is sent until then.
  const likely = [...new Set(state.models.offers.filter((one) => one.person === name).map(({ model }) => model))].sort().map((model) => ({ model }));
  const chosen = hiddenFrom(name).filter((project) => borrow.some((one) => one.person === name && one.project === project));
  return [h("h1", {}, name),
    quiet(person.mine ? "Your own computer. " : "", "What you allow here can be changed or stopped at any time."),
    person.mine && ownModels(name),
    h("section", {}, h("h2", {}, "Projects"), rows(state.projects.map((project) => row(project.name, quiet(`Gets: ${inWords(project.sees[name])}`), button("Change", () => chooseWho(project)))),
      ["You haven’t added a project yet. ", h("a", { href: "#settings/projects" }, "Add one"), " to start."])),
    projectsFor(name).map((project) => {
      const rule = rulesFor(name).find((one) => one.project === project);
      return h("section", {}, h("h2", {}, project), h("ul", { class: "rows" },
        row("Notes and tasks", quiet(rule ? describeRule(rule) : "You approve each one before it is sent."),
          button("Change", () => shareFreely(name, rule, project)),
          rule && button("Ask me again", () => confirm(`Ask before sending to ${name}?`, "You approve each note and task again. They keep what they already received.", "Ask me again", "allow-tasks", { person: name, name: project }))),
        !lentFor(name, ANY) && lentRow(name, project), !borrowedFor(name, ANY) && borrowedRow(name, project)));
    }),
    !(lentFor(name, ANY) && borrowedFor(name, ANY)) && h("section", {}, h("h2", {}, "Other projects"),
      quiet(`${state.projects.length ? `Projects that ${name} gets nothing of. ${projectsFor(name).length ? `${projectsFor(name).join(", ")} ${projectsFor(name).length === 1 ? "has its own permission" : "have their own permissions"} above. ` : ""}` : ""}Only for using each other’s models. A project’s name isn’t sent, and its folder can be anywhere on the computer that asks.`),
      h("ul", { class: "rows" }, !lentFor(name, ANY) && lentRow(name, PRIVATE), !borrowedFor(name, ANY) && [chosen.map((project) => borrowedRow(name, project, `${name}’s models for ${project}`)),
        row(`${name}’s models for ${chosen.length ? "other projects" : "you"}`,
          quiet(forPrivate.length ? `${name} allows it for the projects you choose.` : `${name} hasn’t allowed this yet.${likely.length ? " You can already choose projects." : ""}`),
          (forPrivate.length || likely.length) > 0 && button("Choose projects", () => (forPrivate.length ? borrowModels(name, null, forPrivate) : borrowModels(name, null, likely, null, true))))])),
    h("section", {}, h("h2", {}, "Connection"), h("ul", { class: "rows" },
      person.mine && row("Name", quiet(name), rename(name, name)),
      row(person.mine ? "Disconnect this computer" : `Disconnect from ${name}`, quiet("Machine ", h("code", {}, person.machine)),
        button("Remove", () => confirm(`Remove “${name}”?`, person.mine ? "Your computers and the people you are connected with stop sharing with it. They keep what they already received."
          : "You stop sharing with each other, and what they sent is deleted here. They keep what they already received.", "Remove", "remove-person", { name })))))];
}

/** Without a person it is this computer. */
const rename = (person, name) => button("Rename", () => confirm(`Rename “${name}”`,
  "Your other computers, and the people you know, see the new name once they are online. What you allowed stays the same.",
  "Rename", "rename-computer", { person }, field("name", "New name", { value: name, maxlength: 30 })));

function peopleSettings() {
  /** A person's other computers come right after the first one. */
  const people = (mine) => state.people.filter((person) => person.mine === mine).sort((a, b) => a.name.localeCompare(b.name));
  const waiting = (mine) => {
    const suggested = state.suggested.filter((one) => one.mine === mine);
    return suggested.length > 0 && h("div", { class: "box waiting" },
      h("p", { class: "grow" }, mine ? "You added other computers: " : "New to connect: ", h("b", {}, suggested.map((one) => one.name).join(", "))),
      button("Connect", () => acceptComputers(suggested), "main"));
  };
  const about = ({ name }) => {
    const free = rulesFor(name).filter((rule) => rule.share).map((rule) => rule.project);
    const uses = (all) => all.some((rule) => rule.person === name);
    return [free.length ? `Notes for ${free.join(", ")} go without asking` : "You approve each note", uses(state.models.lend) && "can use your models", uses(state.models.borrow) && "you use their models"].filter(Boolean).join(" · ");
  };
  /** One password for all of the person's computers. */
  const passwords = () => {
    const having = (kind) => state.people.filter((person) => person.password === kind).map((person) => person.name);
    const [newer, other, older] = ["newer", "other", "older"].map(having);
    return [
      newer.length > 0 && h("div", { class: "box waiting" }, h("p", { class: "grow" }, "You changed your password on ", h("b", {}, newer.join(", ")), ". Type the new one here once."),
        button("Type it", () => show("Type your new password", h("p", {}, "It then replaces the old one on this computer.", state.passkeys.length > 0 && " Your fingerprints and security keys have to be added again."),
          form(passwordField(), "Continue", async (values) => {
            stayUnlocked(await act("unlock", values));
            return () => dialog.close();
          }, cancel())), "main")),
      other.length > 0 && h("div", { class: "box waiting" }, h("p", { class: "grow" }, "This computer has its own password. You can use the same one everywhere."),
        other.map((name) => button(`Use the password of ${name}`, () => show(`Use the password of ${name} here`,
          h("p", {}, "It replaces the password of this computer, which then also connects with everyone you are connected with there.", state.passkeys.length > 0 && " Your fingerprints and security keys have to be added again."),
          quiet("Someone who learns the password and gets into one of your computers could then approve things on each of them that they get into."),
          form([...field("password", "Current password of this computer", { type: "password" }), ...field("new_password", `Password of ${name}`, { type: "password" })], "Use it here", async (values) => {
            await act("use-password", { ...values, person: name });
            return () => { lock(); dialog.close(); };
          }, cancel()))))),
      older.length > 0 && quiet(`${older.join(", ")} still ${older.length === 1 ? "uses" : "use"} your old password. Type the new one there once.`)];
  };
  const open = (person) => h("li", { class: "open" }, h("a", { href: `#settings/person/${encodeURIComponent(person.name)}` }, h("b", {}, person.name), quiet(about(person))));
  return [h("section", {},
    h("div", { class: "heading" }, h("h2", {}, "People"),
      h("div", { class: "actions" }, button("Use an invite", () => connect(true)), button("Invite someone", () => connect(false)))),
    rows(people(false).map(open), "You are not connected with anyone."), waiting(false)),
  h("section", {},
    h("div", { class: "heading" }, h("h2", {}, "Your computers"),
      h("div", { class: "actions" }, button("Use an invite", () => connectOwn(true)), button("Add a computer", () => connectOwn(false)))),
    rows([state.computer && row(state.computer, quiet("This computer"), rename("", state.computer)), ...people(true).map(open)].filter(Boolean), "Only this one."),
    passwords(), waiting(true))];
}

const projectSettings = () => [h("section", {},
  h("div", { class: "heading" }, h("h2", {}, "Your projects"), button("Add a project", shareProject)),
  rows(state.projects.map((project) => row(project.name, [h("p", { class: "quiet" }, h("code", {}, project.folder)), project.missing && h("p", { class: "error" }, "This folder is gone."),
    quiet(state.people.length ? state.people.map(({ name }) => `${name}: ${inWords(project.sees[name])}`).join(" · ") : "Nobody is connected yet."), project.merge && quiet("Your agents may merge what others did for you if every check passes.")],
    button("Change", () => chooseWho(project)), button("Rename", () => renameProject(project)), button("Stop sharing", () => confirm(`Stop sharing “${project.name}”?`, "Others no longer see this project. They keep what they already received.", "Stop sharing", "remove-project", { name: project.name })))),
  "No project is shared, so nothing is sent.")),
theirProjects(),
state.models.private.length > 0 && h("section", {}, h("h2", {}, "Private, only using someone’s models"),
  h("ul", { class: "rows" }, state.models.private.map(({ name }) => row(name, quiet("Uses the models of ",
    state.models.borrow.filter((one) => one.project === name).map(({ person }, index) => [index > 0 && ", ", personLink(person)])))))) ];

const agentSettings = () => [h("section", {}, h("h2", {}, "Your agents"), agentList()),
  h("section", {}, h("h2", {}, "Tasks from others"), taskSettings()),
  h("section", {}, h("h2", {}, "Agents here work on their own"),
    quiet("Agents you open in a project check notes, take the tasks you allowed and wait for more, without you telling them each time. You can walk away."), aloneSettings())];

/** Connections from before Thisbe, looked for while this page is open. */
async function lookForConnections() {
  if (performance.now() - lookedAt < 60000) return;
  lookedAt = performance.now();
  connections = await act("check-connections", {}).catch(() => connections);
  render();
}

const CLOSE_OLLAMA = [["Linux", "Run “sudo systemctl edit ollama.service” and remove the line with OLLAMA_HOST. Then run “sudo systemctl daemon-reload” and “sudo systemctl restart ollama”."],
  ["Mac", "Turn off anything like “Expose Ollama to the network” in Ollama’s settings. If you set it in a terminal, run “launchctl unsetenv OLLAMA_HOST”. Then quit and open Ollama."],
  ["Windows", "Quit Ollama, delete OLLAMA_HOST from your account’s environment variables, and start Ollama again."]];

function oldConnections() {
  const { direct = [], open_ollama } = connections ?? {};
  if (!direct.length && !open_ollama) return null;
  const remove = ({ name, url, person, missing, everywhere }) => confirm(`Remove “${name}” from Murmur?`,
    `Murmur on this computer then reaches ${person} only through Thisbe. Nothing changes on ${person}. To undo it, add ${url} again on Murmur’s Providers page.`,
    "Remove", "remove-direct", { name }, [
      !everywhere && h("p", { class: "error" }, `Only the projects you allowed can use ${person} through Thisbe. All others lose it. To avoid that, allow it for all projects first.`),
      missing.length > 0 && h("p", { class: "error" }, `These models are not offered through Thisbe now: ${missing.join(", ")}`),
      quiet("Thisbe asks Murmur to do this. A Murmur from before 29 December 2026 also drops any comments in its settings file.")]);
  return h("section", {}, h("h2", {}, "Old connections"), h("ul", { class: "rows" },
    direct.map((one) => row(`${one.name} in Murmur`, quiet(`This goes straight to ${one.person}, which you now also reach through Thisbe. You can keep both. The direct one only works in the same network, and Murmur shows it as offline elsewhere.`),
      button("Remove", () => remove(one)))),
    open_ollama && row("Ollama is open to your network", quiet(`It answers at ${open_ollama} without a password, so others in your network may be able to use it. Thisbe doesn’t need that.`),
      button("How to close it", () => show("Close Ollama to the network",
        h("p", {}, "First make sure that nothing else uses it this way, such as Murmur on another computer. Those connections stop working."),
        CLOSE_OLLAMA.map(([system, text]) => [h("h3", {}, system), h("p", {}, text)]), quiet("Thisbe changes nothing here. This hint goes away once it is closed."), button("Close", () => dialog.close()))))));
}

function modelSettings() {
  const { paused, lend, borrow } = state.models;
  const where = (project) => (project === PRIVATE ? "other projects" : project === ANY ? "all projects" : project);
  const each = (all, text) => all.map((rule) => h("li", { class: "open" }, h("a", { href: `#settings/person/${encodeURIComponent(rule.person)}` }, h("b", {}, text(rule)), quiet(today(rule.today)))));
  return [h("section", {},
    h("div", { class: "heading" }, h("h2", {}, "Your models"),
      lend.length > 0 && button(paused ? "Share again" : "Pause sharing", async () => { await act("pause-models", { on: !paused }).catch(() => {}); refresh(); })),
    paused && lend.length > 0 && h("p", { class: "error" }, "Paused. Nobody else can use your models."),
    rows(each(lend, (rule) => `${rule.person}, for ${where(rule.project)}`), "Nobody else can use them.")),
  h("section", {}, h("h2", {}, "Models of others"),
    rows(each(borrow, (rule) => `${rule.person}’s, for ${rule.project}`), "You don’t use any.")),
  oldConnections(),
  state.people.length > 0 ? h("p", {}, "To allow or change something, open a person: ", state.people.map(({ name }, index) => [index > 0 && ", ", personLink(name)]), ".")
    : quiet("Connect with someone first.")];
}

const privacySettings = () => [h("section", {},
  h("div", { class: "heading" }, h("h2", {}, "Private words"), button("Add a word", () => confirm("Add a private word",
    "A status or note that contains it is never sent.", "Add", "add-word", {}, field("name", "Word or name", { maxlength: 60 })))),
  quiet("Nothing that contains one of these is ever sent."),
  rows(state.words.map((word) => row(word, null, button("Remove", () => confirm(`Remove “${word}”?`, "It can be sent again.", "Remove", "remove-word", { name: word })))),
    "Add names such as clients or private projects.")),
h("section", {}, h("h2", {}, "How you approve"), h("ul", { class: "rows" },
  row("Password", quiet("Always works. It can’t be recovered."), button("Change", () => show("Change the approval password",
    h("p", {}, "It can’t be recovered if you forget it.", state.passkeys.length > 0 && " Your fingerprints and security keys have to be added again."),
    form([...field("password", "Current password", { type: "password" }), ...field("new_password", "New password, at least 12 characters", { type: "password", minlength: 12 }),
      ...field("again", "New password again", { type: "password" })], "Change", async ({ password, new_password, again }) => {
      if (new_password !== again) throw new Error("The new passwords don’t match.");
      await act("change-password", { password, new_password });
      return () => { lock(); dialog.close(); };
    }, cancel())))),
  state.passkeys.map((key) => row(key.name, quiet(`Added ${ago(key.added_at)}`),
    button("Remove", () => confirm(`Remove “${key.name}”?`, "It can no longer approve anything here.", "Remove", "remove-passkey", { id: key.id })))),
  canUsePasskeys() && row("Fingerprint or security key", quiet("Approve with a touch instead of the password."), button("Add", () => show("Add a fingerprint or security key",
    h("p", {}, "You can then approve with a touch instead of the password. Your browser asks for it next."),
    form([...field("name", "Name", { maxlength: 40, placeholder: "My laptop" }), ...passwordField()], "Continue", async (values) => {
      await addPasskey(values);
      return () => dialog.close();
    }, cancel()))))))];

function connectionSettings() {
  const place = (title, now, action, value, text, placeholder) => row(title, quiet(now),
    button("Change", () => confirm(title, text, "Save", action, {}, field("name", "Address", { value, placeholder, required: false }))));
  return [h("section", {}, h("ul", { class: "rows" },
    place("Relay", state.relay ?? "iroh’s public relays", "set-relay", state.relay,
      "Used when two machines can’t reach each other directly. It can’t read what is sent. Leave it empty to use iroh’s public relays.", "https://relay.example.com"),
    place("Notes repository", state.notes_repo ?? "None. Notes only sync directly.", "set-repo", state.notes_repo,
      "A private git repository also syncs notes when a machine is off. Everyone who can open it, and the company that hosts it, can read them, and removed notes stay in its history. Leave it empty to stop using one.", "git@github.com:you/notes.git")))];
}

/** Each page with its name, what it is for, and what is on it. */
const PAGES = {
  people: ["People and computers", "Who you are connected with, and what each of them may do.", peopleSettings],
  projects: ["Projects", "Status, notes and tasks are only shared for these. You choose what each person gets.", projectSettings],
  agents: ["Agents and tasks", "Which agents use Thisbe, and whether they work on tasks from others.", agentSettings],
  models: ["Models", "Whose models are used, and how much today.", modelSettings],
  privacy: ["Privacy and password", "What is never sent, and how you approve things.", privacySettings],
  connection: ["Connection", "How your computers reach each other. Most people never change this.", connectionSettings],
};

function settingsPage(page, name) {
  const open = page === "person" ? "people" : PAGES[page] ? page : "people";
  const [title, about, make] = PAGES[open];
  return [h("nav", { "aria-label": "Settings" }, h("h1", {}, "Settings"), h("ul", {}, Object.entries(PAGES).map(([id, [label, text]]) =>
    h("li", {}, h("a", { href: `#settings/${id}`, "aria-current": id === open ? "true" : undefined }, h("b", {}, label), quiet(text)))))),
  h("div", { class: "page" },
    h("a", { class: "back", href: page === "person" ? "#settings/people" : "#settings" }, page === "person" ? "‹ People and computers" : "‹ Settings"),
    page === "person" ? personSettings(decodeURIComponent(name ?? "")) : [h("h1", {}, title), quiet(about), make()])];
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
