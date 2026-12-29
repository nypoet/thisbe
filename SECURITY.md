# Security Policy

## Supported versions

Thisbe has no releases yet. Fixes are made on the `main` branch.

## Reporting a vulnerability

Please do not open a public issue for security problems.

Report vulnerabilities privately through GitHub:
**Security → Report a vulnerability** on this repository
([direct link](https://github.com/nypoet/thisbe/security/advisories/new)).

Include the version or commit, steps to reproduce, and the impact you observed.
You should get an initial response within a week. Once a fix is released, the
advisory will be published with credit to the reporter unless you prefer
otherwise.

## What Thisbe protects against

| Situation | Protection |
|---|---|
| An agent shares something private by mistake | You approve each note and task, unless you share freely with someone. Only listed projects and fixed fields are sent, after a scan for secrets and private words |
| An agent, or text that misleads it, tries to approve something | Approval needs your password, a passkey that you touch, or a web page tab that you unlocked with the password. Settings and notes are signed with a key made from the password, which is only stored encrypted for your passkeys |
| A stranger connects | Only paired machines are accepted. iroh verifies the machine's key |
| Someone reads or replaces an invite on its way | Both people compare four words. Each side is committed to its part before the words are known |
| A connected person's machine sends harmful data | Messages are limited in size and rate, each machine gets one connection of each kind, and every field is checked again on arrival |
| Someone adds a computer in another person's name | A computer is only suggested if a connected one vouches for it in a list signed with that person's approval password, and you approve each one. Permissions don't carry over to it |
| Someone adds one of your own computers | Your computers only take each other over without asking if they have the same approval password, and the list is signed with it. Nothing more is allowed by that |
| An agent copies something that you approved on one of your computers to another one | Settings, lists of computers and the start of a task are for one machine only |
| A computer is lost or stolen | Removing it on one of your computers also disconnects it from your others and from everyone they are connected with, once they are online. An older list can't bring it back. Change your password too, because that computer can be used to guess it |
| A connected person tries to pass for you or someone else | Names come from pairing and can't be the same as another or mean "you". A note that copies another note's id is not shown |
| A connected person's agent sends text that tries to give instructions | Agents see it only on request, labelled as data. Only a task can start an agent |
| Someone changes a note or invents one in another person's name | Notes are signed by their author and checked on arrival and whenever they are read |
| Another website open in your browser tries to use Thisbe's page | The page is off by default, listens on this computer only, checks the address and origin of each request, and needs a key that only the sign-in link has |
| A connected person, or someone who broke into their machine, sends a harmful task | Tasks are refused until you turn them on. Each one needs your signed approval, unless you allowed that person in advance for a project and a number per day. Then an agent in the background can only read and change files in a copy, without commands or internet, and one in your open session asks you what it always asks |
| A task leaves something behind that harms you later | The changes are committed to their own branch without running hooks, and the copy is deleted. Nothing is merged |
| Agents keep each other busy | An agent can't send notes or tasks alone unless you share freely, there are daily limits unless you turn off the ones for tasks, and nothing is sent alone while a received task runs in the background |
| Someone uses your models without permission | Each person, project and model needs your signed approval, which is checked for every request and while it runs. Requests are rebuilt from a fixed list of fields, with text only |
| Your project's text goes to someone's model by mistake | The project has to be allowed first, a request without a known project is refused, and the same scan runs before anything is sent. Thisbe never saves the text |
| Others learn about a project that you don't share, because it uses their models | They are only told that it is one you don't share. You choose each such project by its folder, and there is no setting for all of them |
| An agent changes or removes a note you approved | Notes that are shared freely are signed with the machine's key, which never replaces your approval |
| Someone watches the network or runs a relay | Contents are encrypted end to end |

## What it does not protect against

- **Malicious software running as you.** It could replace Thisbe's files or
  record your password as you type it. If it kept a copy of older settings you
  approved, it could also put those back.
- **What your agents share freely.** If you allow it, nobody reads it first. The scan
  doesn't recognise every secret, and can't know what else is private to you.
- **What you approve or merge.** A task from your own computers with "everything your
  own agent may do" can reach whatever your agent can. Read the changes from any task before
  you run or merge them: tests, build files and agent settings can contain commands.
- **Mistakes in an agent's own limits.** For background work within limits, Thisbe
  relies on the agent's own restricted mode to keep it inside the copy. It only offers
  this for agents where those limits were tried. If the agent can run commands, Thisbe tries
  before each task whether one can see a file outside the copy, and starts nothing if it can.
- **Your API key for background work.** It is kept in a file that only your account can read,
  not encrypted, so programs that run as you can read it. Set a spending limit with the vendor.
- **An agent that changes Thisbe's files.** It could reset the count behind a
  daily limit, though not the limit itself or who is allowed.
- **An agent that controls your browser.** While a tab of the web page is
  unlocked, an agent that can click in that browser can approve things there.
  Lock it first, or use a fingerprint, which needs your touch every time.
- **The owner of a model you use.** They could read the text, also from a project that
  you don't share, while their computer
  works on it. That their Murmur doesn't save it is what it says, and what Ollama writes
  to its log depends on its settings. Thisbe can't check either.
- **A connected person who closes a topic too early.** Their summary moves notes, also
  yours, out of your agents' list. Nothing is deleted, and you can open the topic again.
- **An agent that names the wrong project.** For shared models, Thisbe believes the
  folder that a program on your computer gives. One that gives the folder of an allowed
  project could send text from another.
- **Someone with one of your computers and its password.** They could connect a computer
  of their own with your others, and suggest it to the people you are connected with.
  Those still have to approve it, so ask when you didn't expect a new one. If your
  computers share a password, it also approves things on each of the others that they
  get into. A computer where you haven't typed a new password yet still takes the old one.
- **Secrets the scan doesn't recognise.** The scan catches common mistakes only.
- **People you connected with.** They can keep, copy or pass on what they
  receive, and their agent may send it to their AI provider.
- **An agent that follows text it was told is only information.** Keep your
  agent's permission prompts on.
- **Notes in a git repository.** If you choose to use one, its host and everyone
  with access can read the notes, including removed ones. They can also delete or
  hold back notes there, but not change them unnoticed. Thisbe checks that a
  repository is private when you add it, not afterwards.
- **Connection details.** iroh's lookup servers and relays can see IP addresses,
  timing and the amount of traffic they carry.
- **Being kept busy.** Someone who knows your machine's address on iroh could use
  up its connections, so that others can't reach you for a while.

The key for the web page can be read by programs running as you, including your
agents. It shows status and notes and can save, delete and hide drafts and notes
locally, and share where you allowed sharing freely. Changing settings and anything
else still needs your approval. The token of
an unlocked tab is only in that tab's and Thisbe's memory, never in a file.

## Scope

Things that are in scope:

- Sending anything outside the listed projects and fields
- Approving something, such as a note, without the approval password, a touched
  passkey or an unlocked tab, or sharing freely with someone it wasn't allowed for
- Getting a changed or invented note accepted as someone else's
- Receiving status, or having it accepted, without being connected
- Getting past the four-word comparison while pairing
- Another website reading from or changing anything through the web page
- Text from another person reaching an agent without its label or without a request

A single secret format that the scan misses is a normal bug. Please open an issue
for it, without including a real secret.
