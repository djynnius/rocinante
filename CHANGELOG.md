# Changelog

All notable changes to Rocinante are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project
adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [1.22.0] — 2026-12-31

Voice notes in the voice you chose, and on Windows stopping a command really
stops it.

### Added

- Voice notes in the voice you chose. Ask the main agent, `ashford` (a loop that
  answers your messages, say) or `monica` for one, and the new `voice_note` tool
  makes it with your `[voice]` settings: Phonon, or ElevenLabs when
  `tts = "elevenlabs"`. Agents used to reach for any speaking program they found.

### Fixed

- `[agents.holden] model = "…"`, which the guide recommends for giving one crew
  member another model, stopped Rocinante from starting with "missing field
  `description`". A crew member's profile without a `description` now changes
  only the keys it names and keeps the rest of the built-in one. With a
  `description` it replaces the built-in one, as before.
- On Windows, stopping a command ends everything it started. `/loop stop`, Esc,
  a timeout, and a hook or check that ran out of time ended only the shell, and
  the program it had started ran on. A command a loop listens to now also ends
  when the terminal is closed.

## [1.21.0] — 2026-12-30

The main agent searches the web and reads pages itself, in every mode, and
names the pages it used.

### Added

- The main agent has `web_search` and `web_fetch` too: it looks things up and
  reads pages without `curl`, so without asking to run a command, and in plan
  mode as well. As before, once it has read outside content, auto mode asks
  before commands until `/clear`. `deny = ["web_search", "web_fetch"]` keeps
  every agent from using them.

### Changed

- `web_fetch` of a page your own machine serves (`http://localhost:3000`) no
  longer counts as outside content, as with `curl`.

## [1.20.0] — 2026-12-30

Loops run in the background. Each `/loop` has an agent of its own, so it no
longer gets in the way of your conversation; say what you want in your own
words, listen for messages with `/loop listen`, and list or stop loops by
number.

### Added

- Loops run in the background. Each `/loop` gets a number and an agent of its
  own (`ashford#1`, `ashford#2`), so it never takes a turn of the main
  conversation, and up to 20 run side by side. `/loop` or `/loops` lists
  them, `/loop stop 2` ends one, `/loop stop all` ends them all.
- `ashford`, the crew's eleventh member, keeps the loops:
  `@ashford show active loops`, `@ashford cancel loop 2`, or ask him for a
  loop in your own words. `@ashford#2 …` talks to one loop, which remembers
  it in later runs.
- `/loop listen …` runs when something arrives instead of on a clock: on a
  local port (web requests, lines, or bare connections), in a file, in what a
  command prints, or as Signal messages through signal-cli.
- `/loop` takes everyday words (`/loop i want you to check the website every
  5 mins`). What Rocinante can't read itself goes to ashford, who sets the
  loop up or asks what is missing.
- A loop ends itself when you said when (`until the build passes`).

### Changed

- A loop's first run comes at once, not after the first interval. Each run
  starts on an empty context with the last report beside it, and one that
  finds nothing new says nothing.
- In `--no-tui` mode, only `y`, `a`, `n` or Enter answers a permission
  question. Anything else is kept as your next message instead of counting
  as a no.

### Fixed

- In `--no-tui` mode, a permission question from the crew that came up while
  the prompt was waiting couldn't be answered: the answer went to the main
  agent as a message.
- In `--no-tui` mode, a burst of output could end all printing for the rest
  of the session.

## [1.19.0] — 2026-12-27

holden and naomi can search the web and read pages, so you can ask holden a
question that needs the web in the crew pane (`@holden …`) while the main
agent works. `/collaboration` opens the crew pane.

### Added

- `web_search` and `web_fetch`: read-only tools for searching the web
  (DuckDuckGo, no key) and reading a page as plain text with its links.
  `naomi` and `holden` have them, so you can ask holden a question that needs
  the web in the crew pane (`@holden …`) while the main agent works. Any
  profile can list them in its `tools`.
- `/collaboration` opens the crew pane, like `/collaborate`.

### Changed

- A read-only agent that reads outside content now marks only itself, not
  the whole session, so a web question to holden doesn't make the main
  agent's auto mode start asking before commands. What it hands the main
  agent (a `task` answer, an `@name report`) arrives fenced as outside
  content and marks the session then.

### Security

- Once an agent has read outside content, a `web_fetch` of an address that
  wasn't in your messages or listed by a page or search result asks first,
  in every mode but turbo: an address the model makes up could carry data
  out. `web_fetch(domain:…)` allow rules and an "always" answer allow a
  site.

## [1.18.0] — 2026-12-25

One-off subagents (`[crew] persistent = false`) that change files now work
in their own copies of the project, as crew members do, and their changes
are merged back when they finish.

### Added

- One-off subagents (`[crew] persistent = false`) that change files now
  work in their own copies of the project too, as crew members do: each
  `task` call gets its own copy, works alongside the main agent and other
  subagents, and its changes are merged back when it finishes, with fred
  settling lines both sides changed. They used to take turns changing the
  project for their whole task.

## [1.17.1] — 2026-12-25

A call stopped before it ran, by a deny rule, a hook or your "no", now
shows which call it was, in line mode, the TUI and on crew task cards.

### Fixed

- A call stopped before it ran now shows which call it was: `⏺ bash: npm
  install` and then `✗ denied: blocked by deny rule …`. That covers a deny
  rule, your hook, your "no", the pre-action review, a `write` from an
  out-of-date copy, an unknown tool, and Esc while waiting for the file
  turn. Line mode used to show only the reason, the TUI showed nothing at
  all, and crew task cards showed the reason without the call.

## [1.17.0] — 2026-12-25

Crew members that change files now work in their own copies of the
project, alongside the main agent and each other, and their changes are
merged back when they finish, with fred settling lines both sides changed.

### Added

- **Crew members work in their own copies of the project.** A member that
  changes files works in a clone of the whole project (`.git` and build
  output included), made in a second or two with next to no disk, so it
  works alongside the main agent and the rest of the crew instead of
  waiting for them. When it finishes, its changes are brought in with a
  three-way merge: changes made in the project meanwhile stay, and where
  both changed the same lines, fred picks what stays or hands them back for
  the member to redo on top. When files changed on both sides fall under
  the same check, the combined files are checked again before they go in.
  The member's reply ends with what was brought in and how each clash was
  settled. Needs a filesystem that clones files (APFS, Btrfs, XFS);
  elsewhere, or with `[crew] copies = false`, members take turns as before.

## [1.16.0] — 2026-12-25

Agents that change files now take turns, so the main agent and the crew
never edit at the same time, and a `write` that would erase changes made
after the file was read is refused.

### Added

- **Agents take turns changing files.** The main agent holds the crew's
  write turn from its first edit or command that runs until its turn ends,
  checks and hooks included. A crew member messaged with `@name` while the
  main agent works on files now waits (`⏳ waits for main`) instead of
  editing at the same time. The main agent waits for a crew member the same
  way and says so. A delegation the main agent makes while it holds the
  turn runs under its hold, ahead of anything else that member has
  waiting, so the two never wait on each other.
- **A `write` from an out-of-date copy is refused**: when the file changed
  after that agent last read it (you in your editor, another agent, a
  command), the agent is told to read it again and keep the new changes,
  instead of erasing them.

### Fixed

- A crew member's status no longer shows a late "writing" after its turn
  ended.

## [1.15.1] — 2026-12-25

A full LESSONS.md can no longer cut off your Rules, and the linter-config
guard sees lint settings kept inside package.json, pyproject.toml,
Cargo.toml and similar files.

### Added

- **The linter-config guard covers settings inside manifests**:
  `eslintConfig`, `prettier`, `stylelint` and `lint-staged` in
  package.json, `[tool.ruff]`, `[tool.mypy]` and the like in pyproject.toml,
  `[lints]` in Cargo.toml, `[flake8]`/`[mypy]`/`[isort]` in setup.cfg and
  tox.ini, `lint`/`fmt` in deno.json. An `edit` or `write` asks only when
  those sections change (a new dependency doesn't); a `bash` command that
  may write such a file asks when it holds lint settings.

### Fixed

- **A full LESSONS.md no longer drops your Rules.** Past its cap, the file
  was cut off where it entered the prompt, which lost the Rules section at
  the end first, with no warning. Now Rules go in first, whole lessons are
  left out from the end of Preferences (never cut mid-sentence), and a
  startup notice says how many. The cap is 3 KB, up from 2, and
  `/remember` and the background pass are told to stay under 2,500
  characters by merging Preferences, never by dropping a Rule.

## [1.15.0] — 2026-12-25

Hooks: your own commands before a tool call, after an edit, and when a
turn ends.

### Added

- **Hooks** (`[[hooks]]`): your own commands at three points of a turn.
  - `before_tool` runs before a tool call; a non-zero exit blocks it, and
    what the hook printed goes to the model as the reason.
  - `after_edit` runs after `edit` or `write` changed a file, for a
    formatter or linter. A failure goes back to the model, and a hook that
    changed the file tells the model to read it again.
  - `turn_end` runs when your turn ends, for a desktop notification, say.

  `match` narrows a hook to files or tools, `{path}` and `ROCINANTE_*`
  variables pass the details, and JSON on stdin passes the rest. Hooks run
  in every mode, turbo included, and for crew members too. A project's
  hooks run only once it's trusted, after yours, with a startup notice
  naming them.

## [1.14.2] — 2026-12-25

In a project you haven't trusted, Rocinante reads and updates only the
BRAINBOX.md it wrote itself.

### Changed

- **BRAINBOX.md in untrusted projects.** A repo can ship one to steer the
  model, so in a project you haven't trusted only the copy Rocinante wrote
  itself is read or updated. It keeps a fingerprint of each copy it writes
  in `~/.rocinante/brainboxes.toml`, outside any repo's reach. A copy that
  came with the project or changed outside Rocinante gets a startup notice
  instead, and never reaches the model that updates the notes. Notes
  already on disk when you upgrade count as Rocinante's own.

## [1.14.1] — 2026-12-25

`glob` and `grep` find dotfiles, and `.rocinante/PILOT.md` waits for
a trusted project like AGENTS.md does.

### Fixed

- `glob` and `grep` see dotfiles: `.eslintrc.json`, `.prettierrc`,
  `.github/workflows/` and the like used to come back as "no files match",
  which sent models the wrong way. They still skip `.git/`, what
  `.gitignore` excludes (now honored outside a git repo too), and caches
  such as `.venv/` unless asked for that folder. The `@` file list in the
  TUI shows dotfiles too.

### Changed

- `.rocinante/PILOT.md` is read only in a trusted project, like AGENTS.md:
  a cloned repo could ship one to steer the model. Until `/trust`, a
  startup notice names it, and `/init` says the file it writes won't be
  read yet.

## [1.14.0] — 2026-12-25

Rocinante checks a small model's work itself: it runs the project's check
after edits, stops a model going round in circles, keeps failed attempts
through compaction, reads the project's AGENTS.md and CLAUDE.md, and
guards against skipping git hooks or loosening lint config.

### Added

- **Checks after edits.** When a turn edits files, Rocinante runs the
  project's check itself and sends any errors back to the model to fix,
  up to twice (`[checks] fix_rounds`). It picks `cargo check`, `go vet`,
  the project's own `tsc`, or a Python syntax check from the files edited,
  or runs `[checks] command`. It shows as a `check` step. A check that
  couldn't finish says "not run", never "passed". The same errors aren't
  resent on later turns. Deny rules always stop it; in normal mode a build
  check runs only in a trusted project or under an allow rule, and an
  untrusted project's config can't set `checks.command`. Crew members and
  subagents check their own edits.
- **Repeated calls.** A tool call repeated with the same arguments and
  the same result comes back with a note from the third time among the
  model's last ten calls, telling it to try something else or say what's
  in the way. At the sixth the turn stops and says why.
- **AGENTS.md and CLAUDE.md.** The instructions a project keeps for coding
  agents are read from the project root into the system prompt, after
  PILOT.md, once the project is trusted (`/trust`); until then a startup
  notice says they were skipped. A CLAUDE.md that only imports AGENTS.md
  is read once; together they're capped at 8 KB. `[defaults]
  instruction_files` sets the list, and `/context` shows their cost.
- **Guards** (`[permissions.guards]`, both on by default). Skipping git
  hooks (`--no-verify`, `git commit -n`, `core.hooksPath`, `HUSKY=0`,
  removing a hook script) is blocked in every mode, turbo included.
  Changing linter or formatter config (`.eslintrc*`, `tsconfig.json`,
  `rustfmt.toml`, …) asks first, in auto mode too, through the edit tools
  or any bash command that mentions the file, and after a "no" the same
  file is refused without asking for the rest of the turn. An untrusted
  project's config can't switch the guards off.

### Changed

- When you decline an action, the model is told it was not done, to say
  so, and not to make the same change another way (it used to be told to
  "try a different approach", which small models took as leave to work
  around the no).
- Compaction summaries keep what was tried and failed, with the reason,
  instead of dropping dead ends, so a small model doesn't retry a failed
  fix after a long session. State nothing has confirmed is marked
  UNCONFIRMED. BRAINBOX's gotchas keep failed approaches too.

## [1.13.0] — 2026-12-24

Turbo mode, a crew that follows auto mode, plan-mode questions with
options and fred's recommendation, and selecting, copying and opening
links with the mouse in the TUI.

### Added
- **Turbo mode.** `/turbo` (or `/mode turbo`, `--mode turbo`, or
  `mode = "turbo"` in your own config) grants all access: no permission
  prompts at all, for the main agent and for every crew member and subagent,
  even after outside content, with no pre-action review. Only your deny
  rules still block. A red warning stays under the input box for as long
  as turbo is on (`TURBO >` at the `--no-tui` prompt). Shift+Tab leaves
  turbo but never cycles into it, and an untrusted project's config can't
  start in it.
- **`/mode` in the TUI** (it was only in `--no-tui`); bare `/mode` shows the
  current mode.
- **Plan mode asks with options, fred recommending.** Its clarifying
  questions (up to 5) now come through a new `ask_user` tool, each with 2 to
  4 options. `fred` picks the recommended one first, on your decision model
  when one is set, and says why or how sure he was. You can always write
  your own answer, or skip a question. In the TUI the questions come one at
  a time on a card; with `--no-tui`, at the prompt.
- **Select and copy in the TUI.** Drag over the conversation to highlight
  text, right-click to copy it (with nothing selected, right-click copies
  the message under the pointer). The system clipboard is used, or the
  terminal's (OSC 52) over SSH.
- **Ctrl+click opens links** in responses: web addresses (also ones that
  wrapped across lines) and markdown link labels.

### Changed
- **↑/↓ move within a multi-row input** first: from the first row ↑ recalls
  the previous prompt, from the last row ↓ the next. The input box also
  breaks pasted text at its newlines now.
- **The crew follows auto mode.** Crew members and `task` subagents always
  ran in normal mode, so in auto every edit or command they made still asked
  you. They now follow the main agent into auto (and turbo) and back out the
  moment you switch, so auto stops asking for them too. The outside-content
  rule still applies to them: after web or MCP content, their commands ask,
  as yours do. Switching to auto while a crew member's question is open
  answers it.

## [1.12.2] — 2026-12-24

A model whose key is missing says so at startup instead of failing at the
first message.

### Fixed
- **A remembered model whose built-in provider has no key** (`nemotron` or
  `nvidia/…` in a terminal without `NVIDIA_API_KEY`) passed for an Ollama
  tag: Rocinante started on it and failed at the first message. Now the
  picker opens and says the key is missing; piped or with `rocinante ask`,
  Rocinante stops at once with that reason. The same holds for Anthropic,
  OpenAI, Gemini, xAI, TypeSafe and Bedrock models; a built-in provider
  without its key warns at startup only when an alias of yours is on it.
- **Aliases on a built-in provider without its key** are no longer listed
  in `/model`.

## [1.12.1] — 2026-12-24

`/model` keeps the models you used, NVIDIA's Nemotron has a built-in alias,
and a model NVIDIA retired sends you to the picker.

### Added
- **A built-in `nemotron` alias.** With `NVIDIA_API_KEY` set, `nemotron` is
  in `/model` (today `nvidia/nemotron-3.5-super-vl-120b-a12b`), and Enter
  at the first launch's NVIDIA question takes it. It lives in Rocinante,
  not in the config file, so a release can point it at a new model when
  NVIDIA retires this one; a `[models.nemotron]` of your own wins.

### Changed
- **A remembered model NVIDIA no longer has** opens the model picker at
  launch, saying so, instead of the session failing at the first message.
  Rocinante checks NVIDIA's free model list; a model missing from it is
  asked once, and only NVIDIA's "no such model" counts.

### Fixed
- **`/model` lists the models you used before**, not only aliases and
  Ollama's tags. Without Ollama (Windows with an NVIDIA key, say), the
  NVIDIA model picked at the first launch went missing from `/model` as
  soon as `/config` added an alias. Rocinante now remembers the last ten
  models chosen and lists those that still work after the aliases and
  Ollama's tags.

## [1.12.0] — 2026-12-23

Google's Gemini Decision 2 decides, and a decision model on Ollama works by
its Ollama name.

### Added
- **Gemini Decision 2.** Google's decision model answers Rocinante's
  decisions through the Gemini Decisions API: with `GEMINI_API_KEY` set,
  `[decisions] model = "gemini/gemini-decision-2"` (or just
  `gemini-decision-2`), no provider to add. Picked as a chat model, it
  says it is a decision model.
- **NVIDIA's decision API** (Nemotron 3.5 Decision) speaks System One:
  the guide shows its `systemone` provider.

### Fixed
- **A decision model on Ollama** (`[decisions] model = "ollama/clef:cloud"`)
  was asked as a chat model, and Ollama refused it with a 400. Rocinante
  now asks Ollama whether the model decides and, if so, asks it on
  Ollama's System One API.

## [1.11.0] — 2026-12-23

Decisions: fred decides, and decision models answer, inside Rocinante or
over a System One API.

### Added
- **Decisions, made by `fred`.** Ask Rocinante to decide something and the
  new built-in `decisions` skill sends every question to `fred`, a new crew
  member who only decides, through the new `decide` tool. One request can
  mix multiple choice, pick-several, true/false, yes/no, number and
  short-answer questions. Each answer is checked against what its question
  asked for; one that doesn't fit is asked again once, then reported as no
  decision instead of a guess. The result names the model and gives fred's
  reason for each answer.
- **Native decision models, in-process.** A decision GGUF (Julia-1, kev,
  and the rest of the openjev, lev, kev, nimble, laya and clef families)
  runs inside Rocinante on its embedded llama.cpp, with nothing to install.
  It answers choice, score and yes/no questions in one forward pass each,
  with its odds, using llama-server's own System One code: the answers
  match `llama-server`'s. A kev, openjev, lev or nimble model
  reads the state once and keeps it, so each further question costs only
  its own words: 16 questions about a 900-token ticket take 4 s on Kev-4B
  instead of 40, and the same state asked again 1.4 s. Picked as a chat
  model, such a GGUF says it is a decision model.
- **System One decision APIs.** A new `type = "systemone"` provider reaches
  TypeSafe's hosted jev (switched on by `TYPESAFE_API_KEY` as the
  `typesafe` provider), a self-hosted OpenJev, or any llama-server running
  a decision model. Busy answers (429, 503, 529) are retried with backoff.
- **`score` questions**: one level of a scale, the levels lowest first.
  On a decision model, `multi` is asked as one yes/no per option, and a
  `number` with a small whole range as a score. Answers it can't give
  (free text, any number) come back as no decision, with a pointer to a
  chat model.
- **`[decisions] model`** chooses the model that decides: a decision GGUF
  (`local/Julia-1-BF16`), a System One model (`typesafe/jev-latest`), or
  any chat model, which fred runs on. Unset, fred uses the session's model.
  A model named in a request ("decide these with jev") overrides it for
  that request.
- **`[decisions] batch_size`** (default 16): questions per payload to the
  decision model. Bigger sets are split across payloads.

## [1.10.3] — 2026-12-16

1.10.2 for Linux, and a crew fix for Windows.

### Fixed
- **Linux builds.** 1.10.2's echo cancellation resamples what the speakers
  play, and the resampler wasn't compiled on Linux, so 1.10.2 shipped for
  macOS and Windows only. Everything in 1.10.2 is in this release.
- **A crew message queued while a member works** waited on a memory check
  against the configured Ollama before joining the queue (about 2 s on
  Windows when Ollama isn't running), so stopping the member could miss
  it. A crew running on a stand-in provider (tests) skips the check.

## [1.10.2] — 2026-12-16

The wake word interrupts a reply read aloud through the computer's own
speakers, not only on headphones.

### Fixed
- **Interrupting a spoken reply without headphones.** On a laptop the
  speakers are louder at the microphone than the person speaking, so the
  wake word was lost under the reply (whisper wrote the reply instead).
  What the speakers play is now taken out of what the microphone hears,
  with WebRTC's echo canceller (AEC3, in pure Rust), tuned to keep the
  speaker's words rather than to remove every trace of the reply. On a
  MacBook's own speakers the default “Roci” interrupted 5 of 5 tries (none
  before), and a reply that said “Rosie” for a minute never interrupted
  itself.
- **Near misses over a reply.** A custom wake word heard in words the reply
  doesn't say gets one more letter of slack (“Nkoyo” heard as “Kyoyo” or
  “Joyo”); the reply's own words never count.

## [1.10.1] — 2026-12-15

Local models get as much context as fits in memory, cloud models the
budget they're configured for, and replies with math or `Q4_K_M`-style
names read correctly.

### Added
- **Memory profiles** (`[defaults] ram_profile`, `/ram`): how much memory
  a local model may take, from Low (2 GB) through Medium (6), High (12),
  xHigh (20) to Ultra (32 GB, or three-quarters of a bigger machine). The
  first launch picks the largest that fits in three-quarters of the
  machine's memory (or an NVIDIA GPU's, when larger) and saves it.
- **A local model's context is fitted to memory.** `num_ctx` is now the
  most context wanted: a local model runs with the largest context, up to
  that and what it was trained for, that fits the profile, and says so when
  that is less (`Phi-4-mini runs with 63488 tokens of context: 131072 would
  need 18.9 GB…`). What it needs is worked out from its weights and its
  metadata (sliding-window and hybrid models keep less; Ollama keeps a
  context per parallel slot). On a Mac the GPU's limit (about two-thirds of
  memory up to 36 GB) counts too, for llama.cpp on the GPU. The main agent,
  helpers, crew, critic and context gauge all use the fitted size.
- **A model too big even with 8192 tokens of context** opens the `/ram`
  slider (←→ choose, Enter saves and switches, Esc keeps the current
  model); when no profile would fit, it says what the model needs and why.
  A too-big starting model is named at launch, and a helper or crew member
  on one is refused with the reason.
- **Cloud models get a real context budget.** Anthropic, OpenAI, NVIDIA,
  Bedrock and Gemini models were budgeted at 32k whatever their `num_ctx`
  said, so long conversations were summarized early; they now get their
  alias's `num_ctx`, else `[defaults] num_ctx` up to 131072. Ollama `:cloud`
  models get `num_ctx` up to the window Ollama reports for them.

### Changed
- **`[defaults] num_ctx` defaults to 131072** (was 32768): local models
  take only what fits, so a larger default is safe.
- **Switching models frees memory now**: leaving an Ollama model on this
  machine unloads it (only when it is loaded), and leaving a GGUF for a
  model that isn't one frees it, instead of holding them for `keep_alive`.

### Fixed
- **A GGUF whose context could not be created no longer stays in
  memory.** The model's weights were kept, several GB, with nothing shown
  as loaded.
- **A reply that runs out of GPU memory no longer breaks the ones after
  it.** llama.cpp's Metal backend stays in an error state after a failed
  decode; the context is now rebuilt on the next turn.
- **A project's config can't raise the memory profile** until you
  `/trust` it.
- **Underscores inside a word stay as typed.** `Q4_K_M` showed as
  `Q4KM` with the `K` in italic (a highlighted block in tmux); like
  standard markdown, `_` now only marks emphasis at the edge of a word.
- **Math reads as text.** `$\approx 5\text{ GB}$`, `$\rightarrow$` and
  `$\approx 60\%$` showed as raw LaTeX; inline and `$$` math is now shown
  in Unicode (`≈ 5 GB`, `→`, `≈ 60%`), in tables too. Dollar amounts
  (`$5 and $10`) are left alone.
- **Emphasis on terminals without italic.** Where `TERM` is `screen` (tmux's
  long-standing default), italic is drawn as reverse video; `*emphasis*`
  is shown in a colour there instead.

## [1.10.0] — 2026-12-10

Outside content is data, never instructions.

### Security
- **Prompt-injection guard.** Text from a web page, an API response or an
  MCP server can be written to steer the model (an HTML comment telling
  "the AI agent" to run something). Three layers now stand against it:
  - every system prompt, the crew's included, says tool results are data
    and only the user's messages are instructions;
  - outside content reaches the model labelled with its source and fenced
    with a random id it can't close early, with HTML comments removed;
    invisible Unicode tag characters are removed from every tool result
    and text-reordering controls are shown as `<U+202E>`;
  - enforced by Rocinante, not the model: once a session has read outside
    content, auto mode asks before every command and MCP call, and before
    edits outside the project or to `.rocinante/` and `.git/`, until
    `/clear`. The question names the source. Allow rules still apply.
  Outside means a `bash` command that fetches from another machine
  (`curl`, `wget`, `gh`, `ssh`, `git clone`, a script naming a URL; not
  `localhost`) and every MCP result.

## [1.9.2] — 2026-12-05

Highlighted code reads as coloured text in every terminal.

### Fixed
- **No blocks of colour behind words in code.** Monokai sets italic on
  function parameters, string prefixes (`r'…'`, `f'…'`), shell flags and
  CSS property names, and a terminal without italics (tmux on
  `screen-256color`, a common default) draws italic as reverse video, so
  those words showed as coloured tags instead of coloured text. Code is
  no longer italic anywhere; the colours are unchanged.

## [1.9.1] — 2026-12-04

Scripts inside shell commands get the same treatment as code in replies.

### Fixed
- **Scripts in shell commands are highlighted too.** A multi-line `bash`
  call showed its script as one cyan block; now everything after the
  command's first line is drawn as a code block (Monokai, line numbers,
  indent guides) in its own language: `Rscript -e "…"` as R, `python3 -c`
  as Python, `node -e` as JavaScript, a heredoc by the file it writes
  (`cat > page.html <<'EOF'` as HTML) or the interpreter reading it
  (`python3 - <<'PY'`), and anything else as shell.

## [1.9.0] — 2026-12-04

Code in replies reads like it does in an editor.

### Added
- **Code blocks are highlighted, with line numbers.** Fenced code in
  replies is coloured in Monokai (on Monokai's background) by its
  language tag, using bat's grammars (Rust, Python, TypeScript, Go, TOML,
  shell and the rest), each line is numbered in a gutter, and faint indent
  guides mark each level of nesting (unbroken across blank lines); long
  lines wrap under the gutter. A block still streaming in is highlighted as it arrives,
  and blocks already on screen are cached, so the transcript stays smooth.

## [1.8.1] — 2026-12-04

A custom `/talk` wake word interrupts replies like “Roci” does.

### Fixed
- **A custom wake word now stops a reply too.** Over a reply whisper
  hears less, and wrote “Nkoyo, stop” as “And Kyo, stop”, so only “Roci”
  (which has a list of measured spellings) interrupted. A word of five
  letters or more now answers to a one-letter slip (two from eight
  letters), and a word opening with “N” or “M” before a consonant also
  answers to the forms without it (“Koyo”, “and Koyo”, “in Koyo”).
  `ROCINANTE_LOG=voice=debug` logs what was heard over each reply.

## [1.8.0] — 2026-12-03

NVIDIA's hosted models as a way in without Ollama, and `/talk` grows a
wake word, voices, and manners while it thinks.

### Added
- **A wake word for `/talk`.** Nothing you say is sent until Rocinante
  hears “Roci” (“Roci, run the tests” sends “Run the tests”); the
  conversation then stays open until about 30 seconds pass with nobody
  speaking and nothing running. Saying “Roci” while a reply is read aloud
  stops it and listens for what you want instead. `/talk wake Jarvis`
  teaches your own word (say it three times); `/talk wake off` sends
  everything heard, as before.
- **Voices.** `/talk voices` lists four voices to read replies in (Zoey and
  Easton, American; Maeve and Alfie, British); `/talk voice Maeve` plays a
  line and keeps it as `[voice] voice`.
- **ElevenLabs, optionally.** `[voice] tts = "elevenlabs"` with
  `ELEVENLABS_API_KEY` reads replies in any voice from your ElevenLabs
  library. The reply text is sent to ElevenLabs and uses your credits;
  listening stays on this machine, and Phonon takes over if ElevenLabs
  can't be reached.
- **No awkward silences.** If a spoken message gets no reply within a
  couple of seconds, Rocinante says so (“Hmm, let me think about that for a
  moment”, or “Give me a moment, let me look into that” once it is reading
  files or running commands), and in a long quiet turn adds “Still working
  on it” once. Ask “Roci, are you done?” mid-turn and it answers at once
  (“Please give me a moment, I'm still on it. I'm reading app.rs right
  now”) without stopping. `[voice] fillers = false` turns the thinking
  lines off.
- **Start on NVIDIA when Ollama isn't there.** With `NVIDIA_API_KEY` set
  (free from build.nvidia.com), Rocinante switches on an `nvidia` provider
  by itself, like it does for the other cloud keys. On a first launch where
  Ollama isn't running or has no models, it asks which NVIDIA model to use:
  Enter alone takes `nvidia/nemotron-3.5-super-vl-120b-a12b`, and a bare
  name such as `nemotron-3.5-lightning-30b-a3b` is taken as NVIDIA's own
  (other publishers' models keep their prefix, `meta/llama-3.3-70b-instruct`).
  Rocinante checks that the model answers before starting on it, and
  remembers it for next time. If it doesn't answer, Rocinante says why (no
  such model, a key NVIDIA turned down, too many requests, no network) and
  asks for the NVIDIA model to connect to again. Tab (or `local` with
  `--no-tui`) goes to the models on this machine instead.

## [1.7.1] — 2026-12-03

Quitting after using a local model no longer crashes on macOS.

### Fixed
- **No crash report when you quit after using a local model.** On macOS,
  quitting Rocinante after a local (llama.cpp) model had run printed
  `GGML_ASSERT([rsets->data count] == 0) failed` and a backtrace, and
  ended with "abort". The model was still on the GPU when Rocinante
  exited; it is now freed first.

## [1.7.0] — 2026-12-03

Amazon Bedrock and xAI's Grok join the cloud providers.

### Added
- **Amazon Bedrock.** Any model on Bedrock's Converse API works, by its
  model ID or inference profile: `rocinante --model
  bedrock/amazon.nova-pro-v1:0`. Replies stream, tools work, and the
  models that can see (Claude, Nova except Micro, Llama 3.2 Vision,
  Llama 4, Pixtral) get screenshots. Rocinante signs in with a Bedrock API
  key in `AWS_BEARER_TOKEN_BEDROCK`, or with IAM access keys from the
  environment or `~/.aws/credentials`, and switches the `bedrock` provider
  on by itself when it finds any of them. The region comes from
  `AWS_REGION`, `AWS_DEFAULT_REGION`, `~/.aws/config`, or `region` in a
  `[providers.bedrock]` section. AWS SSO and assumed roles are not
  supported. See "Amazon Bedrock" in the guide.
- **Grok.** Setting `XAI_API_KEY` adds an `xai` provider (xAI's
  OpenAI-compatible API), so `rocinante --model xai/<model>` works with no
  config.

### Changed
- **An API key variable that is set but empty counts as not set**, so its
  provider is switched off with a warning instead of failing on its first
  request.

## [1.6.2] — 2026-12-03

A missing API key no longer stops Rocinante from starting.

### Fixed
- **A provider whose API key isn't set is switched off, not fatal.** A
  cloud provider in your config (for example NVIDIA through
  `[providers.nvidia]`) whose `api_key_env` variable isn't set used to stop
  Rocinante with "provider `nvidia` needs environment variable
  `NVIDIA_API_KEY`". Now Rocinante starts, says which key is missing and
  which models are off, and leaves those models out of the picker and
  `/model`. Choosing one anyway names the missing key; a remembered model
  on that provider sends you to the picker.
- **Startup warnings keep their underscores.** Names like
  `NVIDIA_API_KEY` and `local_model_dir` showed as `NVIDIAAPIKEY` and
  `localmodeldir` in the full-screen view.

## [1.6.1] — 2026-11-28

Rocinante on Windows no longer needs the Visual C++ Redistributable.

### Fixed
- **Windows builds run without the Visual C++ Redistributable.** The x64
  and Arm64 `rocinante.exe` loaded the Visual C++ runtime
  (`vcruntime140.dll`, `msvcp140.dll`), so on a PC without it they would
  not start. They now carry the runtime inside the exe.

## [1.6.0] — 2026-11-28

Windows on Arm gets a native Arm64 build.

### Upgrading
- **If you installed the x64 build on Windows on Arm**, re-run the
  installer to switch to the Arm64 one. `/update` keeps the build you
  have, so on its own it would stay on x64.

### Added
- **Native Windows Arm64 build** (`rocinante-aarch64-pc-windows-msvc.zip`).
  The PowerShell installer picks it on Windows on Arm, `/update` fetches
  it, and the scoop and winget manifests list it. Local models run
  natively instead of through x64 emulation.

### Fixed
- **The PowerShell installer works on Windows on Arm.** It used to stop
  with "No prebuilt Windows binary for Arm64". For a release pinned with
  `ROCINANTE_VERSION` from before 1.6.0, it installs the x64 build, which
  Windows 11 runs through its x64 emulation; Windows 10 on Arm can't, and
  the installer says so.

## [1.5.0] — 2026-11-22

Critical thinking (the `/thinking` critic) now starts off, so answers arrive
faster; `/thinking` turns it on.

### Upgrading
- **To keep the critic on from the start**, add `enabled = true` under
  `[scrutiny]` in `~/.rocinante/config.toml`. Configs that already say so
  are unchanged.

### Changed
- **Critical thinking starts off.** Answers and finished work reach you
  unreviewed until you type `/thinking`; the status line shows
  `⚖ thinking off` until then. The model's own reasoning (`/think`) was
  already off by default and is unchanged.
- **`/thinking` turns on your `[scrutiny]` levels.** It switches on the
  `answers` and `work` settings from your config (for example
  `answers = "all"`), not a fixed pair; with neither set, it reviews
  substantial answers and finished work, as before.

## [1.4.0] — 2026-11-19

The agent can look at your pages: it opens them in its own Chrome window,
sees them (or reads them as text), and clicks through them to find bugs.

### Upgrading
- **Older versions reject a config with a `[browser]` section**, so add one
  only after upgrading.
- **In normal mode the first browser action asks for permission**: press
  `a` to allow it for the session.

### Added
- **The agent can look at your pages.** The new `browser` tool opens this
  project's web pages in Rocinante's own Chrome window (its own "Rocinante"
  profile; no extension, and your tabs and logins are never touched). It
  takes screenshots, reads the page as text with numbered elements, clicks,
  types, scrolls, tries phone sizes, and reads the console, so a model can
  find layout bugs and fix them. The text snapshot flags sideways scrolling,
  broken images, covered buttons and a missing viewport tag. Needs Chrome,
  Chromium, Edge or Brave.
- **It stays on your site**: `open` takes only files in the project or an
  address on this machine, and Rocinante (not the model) stops the page from
  going anywhere else. Pop-ups are closed, downloads are off, and yes/no
  dialogs are answered no. The window closes when Rocinante does, even if
  the terminal is just closed.
- **Images reach models that can see.** Tool results can carry images, sent
  to Ollama vision models (Rocinante asks Ollama which models can see),
  Anthropic, Gemini and OpenAI-compatible models. Other models get a note in
  the image's place. Only the two newest images stay in the conversation,
  and none are written to the session file.

## [1.3.0] — 2026-11-18

No model is built in any more: the first launch lists Ollama's models, or
the GGUF files on your machine when Ollama isn't running.

### Upgrading
- **If you had picked `main`**, the next launch asks for a model again,
  since the alias is gone. Pick once and it's remembered.
- **To keep the crew on one model**, set `[agents.<name>] model = …` for
  each, or pin them all for a session with `/submodel <model>`.
- **Configs that say `main`** (an agent's `model = "main"`, or `[defaults]
  model = "main"`) keep working: without a `main` alias of your own, `main`
  means the model you're on. Define `[models.main]` to keep a fixed one.

### Changed
- **No model is built in any more.** Rocinante used to ship a `main` alias
  for `glm-5.2:cloud`; it is gone. The first launch lists Ollama's models to
  scroll through and pick from, and remembers the choice as before.
- **Without Ollama, the first launch offers models on your machine.** When
  Ollama isn't running, or has no models yet, the picker works like
  `/localmodel`: it lists the GGUF files in your model folder, or asks you
  to type the folder or the path to one `.gguf` file. Leaving with nothing
  chosen (Esc, or Enter on an empty line) warns that Rocinante will quit;
  doing it again quits.
- **The crew follows your model.** The built-in agents (naomi, alex, …)
  used to run on `main`, which was `glm-5.2:cloud` whatever model you chose.
  Now they name no model: they run on whatever model you're on, and switch
  when you `/model`. An `[agents.*]` profile can leave `model` out to do the
  same.
- **`[defaults] model` sets the model to start on** when none is remembered
  (it used to be ignored). A project config can't set it until you `/trust`
  it.

## [1.2.0] — 2026-11-17

You can talk to Rocinante now, and hear it answer: `/talk`.

### Upgrading
Existing configs load unchanged.
- **The first `/talk` downloads its models** into `~/.rocinante/voice/`:
  about 117 MB with speakers (listening and the voice), 61 MB without.
  Nothing is downloaded until you use it.
- **Older versions reject a config with a `[voice]` section**, so add one
  only after upgrading.
- **On Linux**, `/talk` listens through `parecord` or `arecord` and speaks
  through `pacat` or `aplay` (packages `pulseaudio-utils` or `alsa-utils`).

### Added

- **Documentation site** at https://djynnius.github.io/rocinante/, built
  with mdBook from `docs/GUIDE.md` (`scripts/build-docs-site.py`,
  `.github/workflows/docs.yml`). It also serves the installers, so
  `curl -fsSL https://djynnius.github.io/rocinante/install.sh | sh` works, and
  `llms.txt` / `llms-full.txt` for language models.
- **`/talk`: talk to Rocinante, and hear it answer.** Speak, pause, and
  what you said is sent as your message (marked 🎙); replies are read
  aloud as they stream in. `/talk Donald` tells the model who it is
  talking to; `/talk` again or `/talk off` stops. Speech said while a
  turn runs goes out when it finishes. Speech recognition is whisper.cpp
  1.9.5, compiled into Rocinante on the same ggml as the embedded llama.cpp
  (GPU on Macs); the Silero voice-activity model cuts speech at natural
  pauses and ignores noise. The models (~61 MB) download on the first
  `/talk` into `~/.rocinante/voice/`, checked against pinned SHA-256 hashes.
  `/talk` explains why it can't start over SSH, without a microphone, on
  Linux without `parecord`/`arecord`, or on a pre-2013 x86 CPU, and spots a
  muted microphone (or a macOS terminal without microphone permission).
  While it is on, the system prompt tells the model its messages are speech
  transcripts. Linux records through `parecord`/`arecord` because the
  release binaries are static.
- **Replies read aloud with Phonon** (Gradium's 31M-parameter on-device
  TTS, Apache-2.0; the `ptts` runtime is pure Rust): speech starts with the
  reply's first sentence, about ten times faster than real time on one CPU
  core. Code blocks and tables are not read out ("the code is on screen");
  Esc or typing stops a reply; the microphone pauses while Rocinante
  speaks. `/talk quiet` / `/talk aloud` switch it for the session. The
  4-bit model (56 MB) downloads with the speech models when there are
  speakers; without speakers `/talk` listens and replies stay on screen.
  Linux plays through `pacat`/`aplay`.
- **`[voice]` config**: `stt_model` (`tiny.en` | `base.en` | `small.en`),
  `pause_ms` and `speak`. Versions before this one reject a config with `[voice]`.
- `scripts/vendor-whisper.sh` refreshes the vendored whisper.cpp, refusing a
  release whose ggml differs from llama-cpp-sys-2's.

### Fixed

- **Mode switches take effect immediately.** Shift+Tab used to apply only
  after the running turn ended. Now the agent's next tool call uses the new
  mode: switching to `normal` mid-turn makes the next edit or command ask,
  switching to `auto` stops the asking (a permission question already open is
  approved and closes), and switching to or from `plan` swaps the plan-mode
  instructions in the system prompt before the model's next step — which
  never happened after startup before.

## [1.1.0] — 2026-11-11

Rocinante now runs GGUF models itself: llama.cpp is built in.

### Upgrading
Existing configs load unchanged. Two things behave differently:
- **The mouse wheel scrolls what is under the pointer**, which means
  Rocinante captures the mouse: select text with **Shift+drag** (Option+drag
  in macOS Terminal and iTerm2). `/mouse off`, or `[defaults] mouse = false`,
  gives the mouse back to the terminal for plain click-drag selection.
- **Building from source needs CMake, a C++17 compiler and libclang** for the
  embedded llama.cpp; `cargo build -p rocinante-cli --no-default-features`
  builds without it. Release binaries need nothing extra.

### Added

- **Embedded llama.cpp.** GGUF models run inside Rocinante, with no Ollama or
  `llama-server` to install. `/localmodel` lists the model folder in a picker
  (the first time it asks for the folder and saves it as `[defaults]
  local_model_dir`), `/localmodel /path/to/model.gguf` uses any file,
  `/localmodel alias <alias> <model>` saves a `[models]` alias, and local
  models are `local/<name>` everywhere (`/model`, `--model`). llama.cpp's own
  chat templates, tool-call parsers and lazy tool-call grammars drive tool
  use, and the KV cache is reused between turns (with state checkpoints at
  message boundaries for hybrid, recurrent and sliding-window models). The
  status line shows `⧗ loading model` and `⧗ reading prompt n/N` while it
  works. CPU everywhere (x86-64 needs AVX2), Metal on Apple Silicon. The
  built-in provider is `[providers.local] type = "llamacpp"` (`threads`,
  `gpu_layers`).
- **`/thinking`** toggles critical thinking (answer and work review) in one
  go and restores the previous level when turned back on; the status line
  always shows `⚖ thinking` or `⚖ thinking off`, `/thinking status` reports
  it, and the agent knows the setting when asked.
- **Mouse wheel scrolls what is under the pointer**: the conversation, the
  right pane (crew feed, context breakdown) or, over the input box, the prompt
  history. Text selection is Shift+drag while the mouse is captured; `/mouse`
  and `[defaults] mouse` turn capture off.
- **Crew colours**: each member gets a session colour in order of first
  contact (blue, magenta, green, amber, …) in the roster, the feed and the
  transcript.
- **The crew know each other and Rocinante**: every subagent's prompt lists
  the roster with holden as captain, and points at the user guide (now
  bundled in the binary) for questions about Rocinante itself; a new built-in
  `rocinante-help` skill does the same for the main agent.

### Changed

- The crew and context panes show how to close them on their bottom line,
  and a bare `/collaborate` now toggles the crew pane.
- Building Rocinante from source now needs CMake, a C++17 compiler and
  libclang for the embedded llama.cpp (`--no-default-features` builds
  without it).

### Security

- A project's untrusted `.rocinante/config.toml` can no longer select a local
  GGUF file (`defaults.local_model_dir`, and `[models]` entries or
  `defaults.model` that load one are dropped), since llama.cpp parses model
  files in-process.

## [1.0.0] — 2026-11-09

Config keys, slash commands and CLI flags now follow semantic versioning:
a breaking change to any of them waits for 2.0.

### Upgrading
Existing configs load unchanged (`[verification]` is read as `[scrutiny]`).
Three defaults change what you will notice:
- **Answer review is on.** Substantial answers get one critic call before
  they are shown (more latency and, on cloud models, more tokens). Restore
  the old behavior with `[scrutiny] answers = "off"`.
- **Delegations go to persistent crew members** that keep their context.
  `[crew] persistent = false` restores a fresh subagent per task.
- **Ollama Cloud is capped at 3 concurrent requests**, the pay-as-you-go and
  Pro limit. On Max or Team plans set `[providers.ollama] cloud_concurrency
  = 10`, or large fan-outs queue where they used to run at once.

### Added
- **Scrutiny gate** (`[scrutiny]`, `/scrutiny`). Before a turn's answer
  reaches you, a critic reviews it against the ask, the agent's actions and
  the evidence in tool results; concrete defects trigger a silent revision
  (tools allowed), then a second review, up to `max_revisions` (default 1).
  The draft streams dim like thinking and the released answer replaces it.
  History and the session file keep only the ask, the tool exchanges and the
  released answer. Reviews substantial answers by default (≥ 400 chars, turns
  that did work, plan-mode plans; never a short question back); `answers =
  "all"` or `"off"` to change. The critic is the main model unless pinned with
  `model` / `/scrutiny model <name>`; a pinned critic that fails falls back to
  self-scrutiny with one notice, and an unreachable critic releases the answer
  unreviewed. Critic tokens count in the sidebar totals. `show = hidden |
  badge | findings` controls what you see (`⚖ reviewing`, `⚖ 1 revision`, the
  critique). The LESSONS.md rules are review criteria. Optional pre-action
  review (`actions = "risky"`): in auto mode the critic vets bash commands no
  allow rule covers and large edits before they run.
- **Slot-aware scheduler.** Every model call (main agent, subagents, crew,
  critic, compaction, memory and learning updates) takes a slot in its
  backend's lane: Ollama Cloud (`cloud_concurrency`, default 3), each loaded
  local model (`num_parallel`, `"auto"` from `OLLAMA_NUM_PARALLEL` or
  `/api/ps`), each other provider (`concurrency`, default 4). Overflow waits
  (`⏳ waiting for a model slot` on task cards and the status line) instead of
  failing with 429. The sidebar shows `slots 2/3 cloud`; the system prompt
  tells the agent how many delegations run at once and is updated on `/model`
  and `/submodel`. `max_loaded_models = "auto"` learns per session when a
  subagent's local model fits next to the main one and stops unloading it. A
  429 from Ollama Cloud is remembered and the next startup suggests raising
  `cloud_concurrency`. Read-only calls and delegations now start as soon as
  the model finishes emitting each one, overlapping the rest of the stream
  (early dispatch; results still land in call order).
- **Persistent crew and the crew pane.** `task` delegations go to long-lived
  members that keep their context between tasks (`[crew] persistent`,
  `max_idle = "30m"`); one member works one task at a time, queueing the
  rest. `/collaborate` (or `/pane collaborate`) shows the roster — state,
  current step, queue, tokens — and a message feed; `@name <message>` talks
  to a member directly, `@name status` answers without a model call, `@name
  !stop` interrupts and clears its queue, `@name report` sends a summary to the
  main agent. `/pane status|collaborate|context` switches the right pane;
  Shift+PgUp/PgDn scrolls it.
- **Toolbox: ferraus and pixelox without a manual install.** Nine skills
  vendored from ferraus v0.1.4 (`ferraus`, `ferraus-mix`, `ferraus-master`,
  `ferraus-vocals`, `ferraus-stems`, `ferraus-beats`, `ferraus-mix-review`,
  with their reference files) and pixelox v0.4.0 (`pixelox`,
  `pixelox-retouch`) ship built in (`scripts/vendor-skills.sh`). A new
  `requires:` frontmatter key makes a skill tell the model to call the new
  `toolbox` tool when its CLI is missing; the tool installs from the GitHub
  release's `dist-manifest.json` (glibc or musl build per platform), verifies
  the SHA-256, places the binaries in `~/.rocinante/bin` (prepended to PATH
  for `bash`), runs `doctor`, and records the install. `/toolbox` for status,
  install, update, remove. `[toolbox] auto_install = ask | never | always`;
  add other cargo-dist CLIs under `[toolbox.tools.<name>]`;
  `[toolbox.tools.pixelox] mcp = true` registers pixelox's MCP server.
- **`monica`**, a ninth crew member for audio and image work.

### Changed
- `[verification]` is now `[scrutiny]` (the old table and its `auto` key
  still load); `[scrutiny] enabled = false` turns answer and work review off
  at startup but keeps `/verify` and `/scrutiny` working.
- Skill frontmatter that strict YAML rejects (an unquoted `: ` inside a
  description, common in hand-written skills) is now read line by line
  instead of skipping the skill.
- Untrusted project configs also lose `[scrutiny]` and `[toolbox]`.

### Fixed
- Esc now cancels a turn that is still waiting for the model's first byte.
- Cloud-tag subagents no longer pass through the local VRAM gate or get
  `keep_alive = 0`.

## [0.22.0] — 2026-11-08

### Added
- **`threejs` built-in skill — 3D scenes and charts that work offline.**
  Rocinante now ships three.js r187 (plus OrbitControls and
  CSS2DRenderer) inside the binary. Loading the skill writes it to
  `~/.rocinante/skill-files/threejs/`; the agent copies it next to the page
  it builds, so the result opens with a double-click and no internet. The
  bundle is a classic script defining a global `THREE`, because browsers
  refuse ES modules on a page opened from disk. The skill covers 3D bar
  charts, scatter and surface plots, labels, CSV/JSON data via a generated
  `data.js`, and ends with a headless Chrome/Edge check that catches the
  usual blank-page failure (the page records any uncaught error for it).
- **`vuejs` builds offline single pages with bundled Vue 3.5.45.** The
  official global builds (`vue.global.js`, `vue.global.prod.js`) ship in
  the binary. Unless the folder is already a Vue project or the user asks
  for an npm/Vite project, the skill now builds one `index.html` that opens
  with a double-click: it uses the development build, records Vue's errors
  and warnings on the page, and checks it in headless Chrome/Edge — which
  catches the classic weak-model bug of a name missing from `setup()`'s
  return (silent in the production build). Building blocks: lists with
  add/remove, `localStorage` persistence, small components, CSV data via a
  generated `data.js`. The production build is swapped in only for pages
  that will be hosted. Project mode (SFCs, `npm create vue`) is unchanged.
- **Built-in skills can carry files.** A built-in may now bundle files that
  the `skill` tool writes to `~/.rocinante/skill-files/<name>/` on load
  (atomically, rewriting only when the content changed), and the load
  banner names that directory — the same "Files it mentions live in …"
  line discovered skills already get.
- **`[skills] hide`** — names of skills found on disk to leave out of
  Rocinante, e.g. `hide = ["vue"]` for a Claude Code `vue` skill that
  insists on npm projects and crowds out the offline `vuejs` built-in.
  Claude Code still uses hidden skills; built-ins are unaffected, and if a
  hidden skill shared a built-in's name the built-in comes back. Allowed in
  untrusted project configs (it can only remove instructions). Note: older
  Rocinante versions reject the unknown key, so add it after upgrading.
- `scripts/vendor-three.sh <version>` and `scripts/vendor-vue.sh <version>`
  refresh the bundled libraries (maintainers only; need npm). A unit test
  fails until the version named in each skill matches the file shipped.

## [0.21.0] — 2026-09-07

### Changed
- **Alias display swapped.** Model pickers (first-run, `/model` overlay,
  REPL list) now show the real model name with the alias in parens —
  `kimi-k3:cloud  (kimiko)` — and picker filtering matches either name.
  The work interface (TUI sidebar/status/input line, `/context`, REPL
  banner and switch notices) now shows the **alias** while an aliased
  model is active. The delegation briefing also names each alias's
  underlying model.

### Fixed
- The `(current)` / `← current` markers in the `/model` overlay, the REPL
  `/model` listing, and the delegation briefing never matched aliased
  models (alias name compared against the resolved tag); they now mark
  correctly and the overlay preselects the current row.
- Switching models saved the resolved tag instead of the picked name, so
  an alias's settings (`num_ctx`, …) were silently lost on the next
  launch; the picked name is now what's remembered.

## [0.20.0] — 2026-09-07

### Added
- **`rocinante --update`.** Run the self-update from the shell without
  starting a session — same flow as `/update` (checksum-verified atomic
  binary swap; brew/scoop installs are pointed at their package manager).
  Works even when the config is broken or no model server is reachable.

## [0.19.0] — 2026-09-07

### Changed
- **Quitting is instant.** The blocking session-end BRAINBOX.md and
  LESSONS.md updates (up to two LLM calls, 30s each) are gone; both files
  now update only in the background during the session — brainbox every
  5 turns, lessons every 10. `[learning] update_every_turns` default
  changed from 0 to 10; 0 now disables automatic capture entirely
  (`/remember` still works).
- **Leaner token spend per request.**
  - Skills index tightened: ~72-char first-clause triggers, subagents get a
    names-only index (~130 tokens instead of ~1.5k), and the `skill` tool
    schema no longer repeats every skill name in an enum.
  - Tool output byte caps rescaled to the default 32k window: read 48KB
    (was 200KB — larger than the whole window), grep/bash/MCP 24KB,
    glob 20KB. Line caps unchanged; truncation still keeps head + tail.
  - Old tool results are stubbed only once context usage crosses 35% of
    budget, in one batch — history stays byte-stable between turns, so
    Ollama's KV prefix cache keeps its hits instead of re-evaluating the
    prompt every turn.
  - Aux models (brainbox/lessons/verifier) run with `num_ctx` ≤ 8192 when
    they're a different model from the main one — a 4× smaller KV
    allocation for their small one-shot prompts.
  - The compaction summarizer's transcript input is now capped (1.5KB per
    message, 48KB total, oldest dropped first) so its own prompt always
    fits the model window instead of being silently tail-truncated.
  - The read tool drops line-number padding (~2 tokens/line on big reads).

## [0.18.0] — 2026-08-11

### Added
- **Auto-pull of Ollama cloud stubs.** Using a `:cloud` tag that isn't
  present on this machine yet (e.g. `--model minimax-m3:cloud` on a fresh
  install) now just works: if the server 404s the unpulled tag, its
  ~300-byte stub is pulled and the request retried once; and after the first
  successful use the stub is ensured (once per session) so `/api/tags` — and
  the model picker — list the tag from then on. Cloud tags only; non-cloud
  models are never auto-downloaded. Requires `ollama signin` on the machine.

### Fixed
- Fresh machines (commonly Windows) appeared to "hide" cloud models: Ollama
  only lists a cloud tag after its stub has been pulled once per machine, so
  the picker showed on-device models only. Free-typing the tag now works
  first try and gets it listed; the model-not-found error includes the
  `ollama pull` hint.

## [0.17.1] — 2026-08-10

### Fixed
- `@`-file autocomplete now shows forward-slash paths on Windows (the path
  list normalizes the OS separator), fixing a Windows-only test failure.

## [0.17.0] — 2026-08-10

### Added
- **`@` file references** — type `@` in the TUI and a gitignore-aware
  autocomplete lists matching project files and folders (↑↓ to move,
  Tab/Enter to insert, Esc to close). Inserts the path as text; the agent
  reads the file on demand, so context stays lean. The list is built once at
  startup.
- **Question queue** — a prompt typed while a turn is running is now queued
  instead of interrupting. When the turn finishes, Rocinante asks
  `run next queued question? [y/n]` for each queued item in order: `y` runs
  it, `n` skips, Esc pauses the prompts while keeping the queue.
- **`[verification] max_iterations`** (default 3).

### Changed
- **Verification now self-corrects instead of just reporting.** When the
  post-turn checker finds gaps, it feeds them back to the agent as a
  corrective pass and re-checks, up to `max_iterations` times, then certifies
  done. A clean first pass stops immediately. `/verify` drives the same
  iterate-and-fix loop and can be stopped with Esc.
- **Plan mode thinks harder.** It now anticipates likely problems *and their
  solutions* before proposing anything, asks **up to 5** clarifying questions
  **once** (no repeated interrogation), and the plan it presents names the
  pitfalls it foresees and how it will handle each.

## [0.16.1] — 2026-08-10

### Fixed
- Untrack and gitignore `.DS_Store` (it had been committed by accident).

## [0.16.0] — 2026-08-08

### Added
- **`/uninstall`** — remove Rocinante from the machine. Two-step by design:
  bare `/uninstall` only previews; `/uninstall confirm` deletes the binary
  and exits, and `--purge` also wipes `~/.rocinante` (data is kept by
  default). Per-project `.rocinante/` folders are never touched. Homebrew
  and Scoop installs are refused with the right `brew`/`scoop uninstall`
  command; a cargo install is removed with a `cargo uninstall` note.
  (Unix unlinks the running binary; Windows schedules a detached delete.)

## [0.15.0] — 2026-08-08

### Added
- **Learned rules & preferences** — a global `~/.rocinante/LESSONS.md` of
  the user's do/don't rules and preferences, injected into every session
  (shown in `/context`). Populated by **`/remember <rule>`** and by a
  conservative session-end capture that records a rule only on a clear
  signal (a stated preference, a generalizable correction, a recurring
  mistake) — never invented. `[learning]` config (enabled,
  update_every_turns, model).
- **Auto-gated verification** — after a substantial turn (one that edited
  files or ran a command) a background checker compares the result against
  the original ask and posts a non-blocking `✓ matches`/`⚠ gaps` notice;
  **`/verify`** runs it on demand. Optional `[verification] check_command`
  runs the project's tests/build and folds pass/fail into the verdict.
  `[verification]` is stripped from untrusted project config (its
  `check_command` executes a shell command outside the permission engine).

### Changed
- **Markdown tables render as a full bordered box** in the TUI — an outer
  border, `│` column dividers, and a `─` rule between every row (was: only
  column separators and a single header rule).

## [0.14.0] — 2026-08-07

### Changed
- **Clipboard works in the TUI**: mouse capture is dropped so you can
  select transcript text and copy it with the OS shortcut (native terminal
  selection), and bracketed paste is enabled so a multi-line clipboard
  paste lands in the input as one chunk instead of a keystroke stream that
  submitted on the first newline. Trade-off: the mouse wheel no longer
  scrolls the alt-screen — use PgUp/PgDn/arrows.

## [0.13.0] — 2026-08-07

### Added
- **`/clear`**: reset the conversation, keeping the system prompt, so the
  next turn starts fresh (the context gauge resets and `-c` resume picks up
  from the cleared state via a session `Clear` record). **`/clear --all`**
  additionally wipes `.rocinante/BRAINBOX.md` and strips the injected memory
  head from the live prompt, so no prior-session memory carries forward.
  Available in the TUI and the REPL.

## [0.12.0] — 2026-08-07

### Added
- **`/context` dashboard**: a scrollable overlay breaking down what fills
  the context window — system-prompt categories (base, skills index,
  delegation briefing, PILOT, memory), tool schemas, conversation messages,
  and free space, each with tokens and %, plus a per-skill standing-cost
  list, the agents, and the BRAINBOX memory head. The grand total uses the
  provider's real prompt-token count when a turn has run; splits are
  estimates.

### Changed
- **Leaner standing context** (sent every request): the skills index now
  lists each skill with a **short one-line trigger** instead of its full
  trigger-rich description (~2k tokens saved with 40 built-ins; the full
  body still loads when the `skill` tool activates it), and **BRAINBOX**
  injects only its **Goals + Next steps** head with a pointer — the model
  reads the full `.rocinante/BRAINBOX.md` on demand (~1k tokens saved).
  PILOT.md stays fully injected (authoritative project rules).

## [0.11.0] — 2026-08-05

### Changed
- **Thinking text is now transient in the TUI**: the model's grey `∴`
  reasoning streams in while it thinks, then disappears the moment real
  output begins (first assistant token, a tool call, or turn end) instead
  of lingering in the transcript. It was always display-only; now it's
  cleaned up. (The `--no-tui` REPL streams forward-only and is unchanged.)
- **Markdown tables render as aligned columns**: `|…|` rows with a
  `|---|` separator are laid out with each cell padded to its column's max
  width, a rule under the header, and `│` separators — inline styling
  inside cells preserved, and the table shrunk/capped to always fit the
  pane. A pipe block without a separator row falls back to plain text.

## [0.10.0] — 2026-08-05

### Added
- **`github-cli` built-in skill** (built-ins 39 → 40): a weak-model
  checklist for the `gh` CLI — open/review PRs, create/comment issues,
  watch CI/Actions runs, view releases, fork/clone, and script GitHub data
  with `--json … -q`. Complements `git-rescue` (local history) and enforces
  confirmation before outward-facing actions (push to default branch, merge,
  publish a release).

## [0.9.1] — 2026-08-05

### Fixed
- **`/model` no longer lists an aliased model twice**: when an alias points
  at an Ollama tag (e.g. `kimiko` → `kimi-k2.7-code:cloud`), only the alias
  is shown; the raw tag is hidden. Unaliased tags keep their own names, and
  the dedup is scoped per-provider so it never hides an identically-named
  tag on a different provider.

## [0.9.0] — 2026-08-05

### Security
- **Workspace trust for project config**: a project-local
  `.rocinante/config.toml` is now untrusted by default — its
  security-relevant keys (`providers`, `mcp`, `lsp`, `agents`,
  `permissions.allow`, `skills.extra_dirs`, `defaults.mode`) are dropped
  so a cloned repo can't spawn processes, exfiltrate the conversation,
  grant tools, or auto-approve at startup. Harmless keys (`models`,
  `permissions.deny`, `brainbox`, `context`, …) still apply. A startup
  notice lists what was dropped; `/trust` opts a project in (remembered in
  `~/.rocinante/trust.toml`; restart to apply). User-wide config is always
  trusted.
- **Gemini API key** moved from the URL query string to the
  `x-goog-api-key` header, so it can't leak through error messages (query
  strings are not redacted), proxy logs, or surfaced errors.
- **Session transcripts** are created `0600` and `.rocinante/.gitignore`
  is written (`sessions/`, `state.toml`, `*.tmp`) so conversation history
  — which can include approved-secret tool output — stays owner-only and
  out of git.
- **Terminal-escape hardening**: the plain REPL strips control characters
  from model output and tool results before printing, so fetched web
  content can't drive the terminal (e.g. OSC 52 clipboard writes). The TUI
  was already safe.
- **Self-update scratch dir** uses an unpredictable name with exclusive
  create and `0700`, closing a local TOCTOU on the extracted binary.

### Added
- **Instant quit**: the final BRAINBOX.md update is skipped when a
  background refresh already covers every turn — quitting no longer waits
  on a model call unless there is genuinely something new to record.
- **Tool-result pruning**: tool outputs older than the last
  `keep_tool_turns` user turns (default 3) are replaced in context by a
  one-line stub — tool name, size, first line — while the full output
  stays in the session JSONL. Deterministic, instant, survives `-c`
  resume. `[context] keep_tool_turns = 0` disables.
- **Proactive compaction**: at 60% of the context budget old turns are
  summarized in the background and spliced in at the next turn boundary;
  the blocking compaction at 80% becomes a rare fallback. A stale
  background summary (superseded by a manual `/compact`) is discarded, and
  any reload failure falls back to the old context untouched.
- **`[context]` config section**: `model` picks a dedicated (cheaper)
  summarization model with warn-and-fallback to the main model;
  `keep_tool_turns` tunes pruning.
- **PILOT.md staleness check**: at startup, if the README or a root build
  manifest is newer than `.rocinante/PILOT.md`, a notice suggests
  re-running `/init` (mtime comparison only — advisory, never rewrites).
- **`/update` self-update**: user-invoked only — checks GitHub's latest
  release, downloads the platform binary, verifies SHA-256 against the
  published SHA256SUMS, and atomically swaps the executable (restart to
  run it). Every failure mode leaves a runnable binary; Homebrew/Scoop
  installs are deferred to `brew upgrade` / `scoop update` instead of
  being overwritten. No automatic checks, ever.

### Changed
- Compaction summaries now fill a richer template (adds CONSTRAINTS &
  GOTCHAS) with explicit orders: keep exact paths/commands/errors
  verbatim, never reproduce tool-output bodies, drop dead ends.
- **`/config` command**: `/config add alias kimiko for kimi-k2.7-code:cloud
  with num_ctx 256000` submits a canned task and the agent edits
  `~/.rocinante/config.toml` for you (the absolute path is computed
  per-OS, so it works on Windows too); bare `/config` summarizes the
  current config read-only. Available in the TUI and the REPL.
- **`rocinante-config` built-in skill** (built-ins 38 → 39): the `/config`
  command's brain — the full config schema ([models], [defaults],
  [providers], [agents], [permissions], [skills], [mcp], [lsp],
  [brainbox]) as copy-paste TOML snippets with a hard rule set: never
  store API keys (env-var names only), read before editing, surgical
  edits, verify by re-reading.
- **Hot-refreshed `/model`**: every `/model` use (picker or direct switch)
  re-reads the layered config from disk and re-discovers the catalog, so
  aliases added mid-session appear immediately — no restart. Reload
  failures (invalid TOML, unreachable Ollama, >3s discovery) fall back to
  the startup snapshot with a notice; switching to an alias now also
  points the context gauge at its `num_ctx`.

## [0.8.0] — 2026-07-27

### Added
- **Document skills** (built-ins 34 → 38): `docx` (pandoc and python-docx
  routes, tables from DataFrames, edit-under-new-name), `xlsx` (openpyxl
  formatting — number formats, frozen headers, autofilters, formulas,
  charts — plus the pandas fast path), `pptx` (python-pptx decks with the
  one-idea-per-slide discipline, images, tables, speaker notes), and
  `pdf` (route table: quarto for reports, pandoc/weasyprint for prose,
  LibreOffice headless for office-file conversion, reportlab for
  programmatic layout, pdfplumber extraction pointer). All verify their
  output by reopening it and never overwrite input files.

## [0.7.0] — 2026-07-27

### Added
- **Efficiency-aware delegation**: Rocinante inventories every switchable
  model at startup (local sizes and parameter counts from Ollama's
  /api/tags, cloud aliases from config) and briefs the main agent with a
  "models available for delegation" section — and the `task` tool gains an
  optional `model` parameter so a subagent can run on the cheapest
  adequate model (`task[naomi @ qwen3:8b]`). Bad overrides fall back to
  the profile's model instead of failing the delegation.
- **`/effort low|medium|high`** (default **high**; `[defaults] effort`
  configures it): one reasoning knob mapped per provider — Anthropic
  thinking budgets (off / 8k / 16k, with max_tokens headroom), OpenAI
  `reasoning_effort`, Ollama gpt-oss think levels (activation on local
  models stays explicit via `/think`; low always forces thinking off).
  The `∴` indicator in the sidebar, status line, and landing box now
  shows the tier.
- **`/submodel <name>`** pins EVERY subagent run to one model, enforced
  in the task tool itself — it beats profile models and the
  orchestrator's per-call overrides, so "run all subagents with X" is a
  guarantee, not a request. `/submodel clear` releases; the active pin
  shows in the sidebar SESSION panel. Available in both frontends with
  the same validation as `/model`.
- Popups (permission modal, `/model` picker) now sit on a lighter
  `#333333` panel so they read as a raised layer, not just a border.

### Changed
- **Auto mode is now truly hands-off**: commands and subagent spawns run
  without prompting, not just edits. Explicit `[permissions] deny` rules
  remain the guardrail and always block, in every mode. Put protections
  there (e.g. `Bash(git push --force:*)`, `Bash(rm -rf:*)`).
- **Plan mode interrogates before planning**, Claude-CLI style: the agent
  restates the request, investigates read-only, lists assumptions and grey
  areas, asks numbered clarifying questions and waits for answers, then
  presents a file-by-file plan with a verification step and offers to
  execute it in auto mode. The TUI plan-ready notice now points at the
  auto handoff.

## [0.6.0] — 2026-07-27

### Added
- **Web research**: a `web-research` built-in skill lets any model browse
  the internet through the `bash` tool — DuckDuckGo HTML search with a
  stdlib-only parser, page fetch and text extraction, JSON APIs, file
  downloads, and verify-and-cite rules. `miller` (the researcher) gains
  `bash` + `skill` and loads it, so deep-research fan-outs can truly
  search the web.
- **Lakehouse workflow**: `medallion-architecture` (a folder of mixed
  files — spreadsheets, CSV, JSON, Parquet, Word docs — treated as an
  immutable bronze layer; instruction-driven star-schema design with ASK
  gates on grain and schema; silver built as Parquet with reconciliation
  counts) and `ducklake` (DuckLake v1.0: attach, transactional tables,
  snapshots, time travel — syntax verified against the live docs).
  `avasarala` routes to both.
- **Quarto**: `quarto` skill for reproducible .qmd reports, slides, and
  parameterized documents — the natural deliverable step after the
  analysis skills.
- **NLP**: `spacy` (tokenization, NER, lemmas, dependency parses,
  batching, displacy-to-file) and `nltk` (tokenize/clean, stem vs
  lemmatize, frequencies and collocations, VADER sentiment) — each led
  by the model/data-download step that usually strands small models.
- **Recommender systems**: `recommender-systems` — association rules
  with Apriori/FP-Growth (mlxtend) and Eclat (pyECLAT), support/
  confidence/lift with deterministic gates, basket one-hot prep, and
  item-based collaborative filtering evaluated with precision@k against
  a popularity baseline. `camina` routes recommendations and NLP work.
  Built-in skill count: 27 → 34.

### Changed
- Sidebar wordmark is now uniformly letter-spaced — `R O C I N A N T E`
  — instead of a double gap between ROCI and NANTE.

### Fixed
- De-flaked `env_provider_injection`: the test mutated real environment
  variables and raced parallel `load_from` tests; the env lookup is now
  injected so tests never touch the process environment.

## [0.5.0] — 2026-07-26

### Added
- **Skills everywhere**: discovery now scans Claude Code locations
  automatically — `~/.claude/plugins` (deep walk through plugin caches),
  `~/.claude/skills`, and `<project>/.claude/skills` — alongside the native
  `.rocinante` tiers and `[skills] extra_dirs`. Later tiers shadow earlier
  by name; an existing Claude Code install's skills just work, zero config.
- **Install/create skills mid-session**: the `skill` tool rescans all
  directories when asked for a name it doesn't know, so a skill installed
  or created during a session activates without a restart. A new
  `skill-maker` built-in teaches the agent to author skills, install them
  from git or local folders (with a review-before-install rule), and
  troubleshoot loading.
- **Built-in skill library grown from 7 to 27**, all written in a
  weak-model-hardened checklist format (numbered steps, Rules sections,
  copy-paste snippets, deterministic decision tables) so small local models
  can follow them:
  - Data science: `exploratory-data-analysis`, `statistical-modeling`,
    `sql-analytics`, `data-wrangling`
  - Machine learning: `ml-preprocessing`, `ml-modeling`, `ml-evaluation`
  - Tooling: `git-rescue` (safe recovery + recommended deny rules),
    `duckdb`, `ggplot`, `sqlalchemy`, `flask`, `vuejs`, `d3js`,
    `mermaidjs`, `lxc`, `ollama`, `postgresql`
  - `frontend-design`, vendored from anthropics/skills (Apache-2.0)
- **Two new crew members**: `avasarala` (data scientist — EDA, statistics,
  SQL, wrangling) and `camina` (ML engineer — preprocessing, modeling,
  evaluation). Both are write-capable, load the matching skills, and stop
  at decision gates with a recommendation instead of guessing. Subagent
  profiles can now list `"skill"` in `tools` to get the skill tool plus the
  skill index.
- **Prompt history**: Up/Down in the input box recalls previous prompts
  shell-style, restoring the in-progress draft on the way back down.
- **`/model` picker**: `/model` opens a scrollable overlay — arrows to
  move, Enter to switch, Esc to close — instead of printing a text listing.
  `/model <number|name|provider/model>` still switches directly.
- **Wrapping, growing input box**: the input character-wraps and expands
  (up to 8 rows, then scrolls with the cursor kept visible) in both the
  chat view and the landing screen — no more horizontal overflow.

### Changed
- Permission modal: borders in brand magenta, long diff lines wrap instead
  of truncating, and overflowing detail scrolls with
  Up/Down/PageUp/PageDown (`y`/`a`/`n` unchanged).
- Sidebar shows **your** agents and skills by default: built-in crew
  agents appear only while running (spinner) or after acting this turn
  (✓); built-in skills are hidden from the list (still fully usable).
- `/loop` is now discoverable: a landing-screen tip and a `/loop` hint
  next to `/model` and `/think`.
- The original built-in skills' companion prompts and the new library were
  audited for weak local models (glm-class): judgement calls replaced with
  deterministic thresholds, exact function names and JSON tool calls
  spelled out, python3/Agg/savefig fallbacks everywhere.

## [0.4.3] — 2026-07-08

### Changed
- Sidebar brand polish: the `ROCINANTE` wordmark is now bold and
  letter-spaced so it reads larger than the body text, and the three cyan
  rules collapse into a single tight triple-bar rule (`≡`) — the lines sit
  close together like Crush's diagonal strokes instead of a full row apart.
- Mode colors recolored: `NORMAL` #90FCF9, `AUTO` #FF5964, `PLAN` #CB04A5.
  Badge text now auto-picks black or white by background luminance, so every
  mode stays legible (white on the darker Plan magenta).

## [0.4.2] — 2026-07-08

### Changed
- Chat view breathes: a small outer margin keeps the transcript, input box,
  status line, and sidebar from hugging the terminal edges, and the query
  input now pads its text a column off the border. The transcript wrap width
  tracks the new margin so scrolling and wrapping stay exact. Landing screen
  and permission modal are unchanged (their edge-anchored composition is
  deliberate).

## [0.4.1] — 2026-07-08

### Changed
- Sidebar refinement: the divider line is replaced by a whitespace gap
  (cleaner, more modern, matching OpenCode/Crush), and the pane now leads
  with a two-tone `ROCINANTE` brand logo (magenta + cyan) over three cyan
  rules.

## [0.4.0] — 2026-07-08

### Added
- **Markdown rendering** in the TUI transcript: `**bold**` (coral), `*italic*`,
  `` `code` `` and fenced blocks (blue), `# headers` (bold), and
  `[links](url)` (underlined cyan) now render styled instead of showing raw
  syntax. Streaming-safe — half-typed markers render literally until closed.
- **First-run model picker**: on first interactive launch, choose from your
  Ollama models (local + signed-in cloud tags) and any API providers whose
  key is set. The choice is remembered globally in `~/.rocinante/state.toml`
  and becomes the default next time; `/model` switches update it. No more
  hardcoded default model — non-interactive use without a chosen model or
  `--model` gives a clear "select a model" error.

### Changed
- Landing wordmark recolored: `ROCI` magenta (#F433AB), `NANTE` cyan
  (#00B4D8). User prompts now show a cyan `▌` bar instead of `> `.

## [0.3.1] — 2026-07-08

### Changed
- Sidebar AGENTS section now shows agents **running right now** with an
  animated spinner and a live instance count (`⠙ miller ×4`) — so a
  deep-research fan-out of parallel subagents is visible as it happens. A
  finished-this-turn agent shows `✓`, idle shows `○`.

## [0.3.0] — 2026-07-08

### Added
- Built-in crew: six read-only specialist subagents ship by default, named
  after the Rocinante's crew — `naomi` (explorer), `miller` (researcher),
  `alex` (planner), `bobbie` (reviewer), `amos` (debugger), `holden`
  (oracle). They appear in the `task` tool with zero config; repoint any to
  a stronger model with `[agents.<name>] model = …`, or disable with
  `[defaults] builtin_agents = false`.
- Built-in skills embedded in the binary: `deep-research` (fans out parallel
  crew subagents, verifies, synthesizes), `code-review`, `debugging`,
  `writing-tests`, plus research-writing skills `proof-reading`,
  `plagiarism-check`, and `peer-review`. A user SKILL.md of the same name
  overrides; disable all with `[defaults] builtin_skills = false`.
  So "do deep research" now spins up a coordinated multi-agent investigation
  out of the box.

## [0.2.0] — 2026-07-08

### Added
- Redesigned TUI. A landing screen on launch: a two-tone pixel wordmark, a
  centered "Ask anything…" input carrying the mode + model line, keyboard
  hints, a rotating tip, and a `~`/version footer — it dissolves into the
  chat view the moment you type.
- A live right sidebar (terminal width ≥ 96 cols) tracking model and mode,
  token totals with a context-usage gauge, configured agent profiles that
  light up while a subagent runs, available skills, and session state
  (active loop, MCP tool count, LSP readiness). Below 96 cols everything
  folds back into the status line.

## [0.1.2] — 2026-07-08

### Changed
- Release pipeline: the Intel-Mac binary is cross-compiled on Apple
  Silicon runners — `macos-13` Intel runners are scarce enough that both
  prior release attempts stalled in their queue (v0.1.1 never published).

## [0.1.1] — 2026-07-08 *(never published — stalled in the Intel-Mac runner queue)*

### Fixed
- Linux release builds (x86_64 and aarch64 musl): the pinned toolchain was
  missing the cross-compilation target on CI, so v0.1.0 never published
  Linux binaries.

### Added
- `/compact` — manual context compaction in both frontends.
- Plan-mode exit flow: a completed plan-mode turn offers execute-in-normal
  or auto inline (REPL) / a switch hint (TUI).
- Cross-platform shell-tool tests that exercise the Windows command path
  in CI (echo, exit codes, timeout kill, cancellation).

## [0.1.0] — 2026-07-08 *(partial release — Linux binaries missing; superseded by 0.1.1)*

First release: a complete terminal coding agent.

### Core agent
- Agent loop with core tools — `read`, `write`, `edit` (exact-match with
  whitespace-tolerant fallback), `bash`, `grep`/`glob` (embedded ripgrep
  engine, `.gitignore`-aware) — driven by any configured model.
- Permission modes: `normal` (ask), `auto` (auto-approve edits), `plan`
  (read-only), with Claude-Code-style allow/deny rules
  (`Bash(cargo test:*)`); explicit deny always wins.
- Tool-call repair pipeline for local models: prose-scraping of malformed
  calls, JSON-Schema validation with corrective feedback, and Ollama
  constrained-decoding as a last resort.
- Sessions: append-only JSONL transcripts, `-c/--continue` resume,
  automatic context compaction with structured summaries, harness-side
  token accounting with explicit `num_ctx` (defeats silent truncation).
- Parallel execution: read-only tool calls and subagent delegations from
  one message run concurrently with deterministic result ordering; edits
  and commands stay sequential.

### Models and providers
- Providers: Ollama (native API — `num_ctx`, `keep_alive`, `think`,
  structured outputs), OpenAI-compatible, Anthropic, and Gemini; cloud
  providers auto-activate when their API-key env var is set.
- `/model` hot-switching with conversation context preserved; `--model
  ollama` auto-discovers every tag the local server offers.
- Extended thinking: `/think on|off` (Ollama `think` flag, Anthropic
  thinking budget), streamed dim and never stored in context.

### Multi-agent
- `task` tool with config-defined subagent profiles (model, toolset,
  system prompt, turn cap); permission asks bubble to the parent; depth
  cap; VRAM gate serializes cross-model local calls; write-capable
  subagents serialize while read-only scouts run parallel.

### Ecosystem
- MCP client (spec 2025-11-25 via the official `rmcp` SDK): stdio and
  streamable-HTTP servers, tools exposed as `mcp__<server>__<tool>` behind
  the standard permission system.
- LSP integration: lazy per-project language servers (rust-analyzer,
  typescript-language-server, basedpyright/pyright, gopls built in),
  automatic post-edit diagnostics inline in tool results, and an `lsp`
  tool for definition/references/hover/symbols.
- Agent Skills: SKILL.md-compatible discovery (including
  `~/.claude/skills`) with three-tier progressive disclosure.

### Workflow
- `/init` writes `.rocinante/PILOT.md` (project instructions, injected
  every session); `BRAINBOX.md` living memory refreshes in the background
  and at session end for cross-session continuity.
- `/commit`: agent-driven atomic commits; colored unified-diff previews in
  every edit/write permission prompt.
- `/loop <interval> <prompt>` recurring prompts; `/mode`; `/model`;
  `/think`; `/compact` (manual context compaction).
- Plan-mode exit flow: when a plan-mode turn completes, the REPL offers
  execute-in-normal/auto inline and the TUI surfaces a switch hint.

### Interfaces and distribution
- ratatui TUI (default on a TTY) with streaming markdown, tool cards,
  permission modals with diff bodies, mode cycling, token gauge — plus a
  plain REPL (`--no-tui`).
- One-line installers with SHA-256 verification: `install.sh`
  (Linux/macOS, POSIX) and `install.ps1` (Windows); release pipeline
  builds five targets (Linux x86_64/aarch64-musl, macOS x86_64/aarch64,
  Windows x86_64), publishes `SHA256SUMS`, and smoke-tests both installers
  on all three OSes.

[0.16.1]: https://github.com/djynnius/rocinante/releases/tag/v0.16.1
[0.16.0]: https://github.com/djynnius/rocinante/releases/tag/v0.16.0
[0.15.0]: https://github.com/djynnius/rocinante/releases/tag/v0.15.0
[0.14.0]: https://github.com/djynnius/rocinante/releases/tag/v0.14.0
[0.13.0]: https://github.com/djynnius/rocinante/releases/tag/v0.13.0
[0.12.0]: https://github.com/djynnius/rocinante/releases/tag/v0.12.0
[0.11.0]: https://github.com/djynnius/rocinante/releases/tag/v0.11.0
[0.10.0]: https://github.com/djynnius/rocinante/releases/tag/v0.10.0
[0.9.1]: https://github.com/djynnius/rocinante/releases/tag/v0.9.1
[0.9.0]: https://github.com/djynnius/rocinante/releases/tag/v0.9.0
[0.8.0]: https://github.com/djynnius/rocinante/releases/tag/v0.8.0
[0.7.0]: https://github.com/djynnius/rocinante/releases/tag/v0.7.0
[0.6.0]: https://github.com/djynnius/rocinante/releases/tag/v0.6.0
[0.5.0]: https://github.com/djynnius/rocinante/releases/tag/v0.5.0
[0.4.3]: https://github.com/djynnius/rocinante/releases/tag/v0.4.3
[0.4.2]: https://github.com/djynnius/rocinante/releases/tag/v0.4.2
[0.4.1]: https://github.com/djynnius/rocinante/releases/tag/v0.4.1
[0.4.0]: https://github.com/djynnius/rocinante/releases/tag/v0.4.0
[0.3.1]: https://github.com/djynnius/rocinante/releases/tag/v0.3.1
[0.3.0]: https://github.com/djynnius/rocinante/releases/tag/v0.3.0
[0.2.0]: https://github.com/djynnius/rocinante/releases/tag/v0.2.0
[0.1.2]: https://github.com/djynnius/rocinante/releases/tag/v0.1.2
[0.1.1]: https://github.com/djynnius/rocinante/releases/tag/v0.1.1
[0.1.0]: https://github.com/djynnius/rocinante/releases/tag/v0.1.0
