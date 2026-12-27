# Changelog

Notable changes, newest first. Each entry describes what a user can observe.

## Unreleased

### Added
- `/connect` shows what is connected, with where each key comes from, and lets you go on with one,
  give it another key or remove it. Until now nothing could be removed inside a session.
- A model that Ollama loads with too little room for Rune is marked before you choose it, and Rune
  offers to make a copy with 64k of context.

### Changed
- A local server that is not running, or has no model yet, is explained with the command that helps,
  and Enter looks again. A window that is too short is explained once, not twice.
- Asking for the key of a provider that has one already says that the new key takes its place.
- The list of `/model` says that Enter also changes new sessions, and Tab chooses for this session
  alone. `/model ID` says that it is for this session.
- A model that calls no tools stands last in the list with `no tools`, and Rune asks before it is
  used. It failed only with the first message.
- The answer to an edit says that all of it was done instead of counting matches, which models
  took for a reason to look at the file again.
- The grey of keys, times, costs and notes is brighter in every dark palette. It was too dark to
  read well on the backgrounds of Windows Terminal, VS Code and others, and the signs between two
  facts could not be seen at all. On a terminal with 16 colours the accent is cyan, since blue on
  black is the hardest to read.
- A colour means one thing. Green is only what is done or added; code in a sentence has the
  background of code instead, the context reading is grey, amber from 80% and red from 95%, and
  the prompt sign no longer changes with the mode and looks the same in every list. Headings
  below the second level are bold without a colour. The background of code can be seen on light
  terminals and in VS Code.
- The status row begins with what limits the session, the mode and what waits, then says where it
  is and what it used, with `·` between: `auto · claude-sonnet-5-6 · main · ctx 12% · $0.06`. Set
  `statusline` for another order.
- The answer of a command stands under the command as you typed it, set in and with an empty line
  above. The answers of `/tasks`, `/permissions` and others ran into one another.
- The menu that `/` opens shows eight commands, what people do most first (`/model`, `/undo`,
  `/diff`, `/resume`), each with a short explanation that fits an 80 column terminal and ends with
  `…` where a narrower one cuts it. What can follow a command is shown once its name is complete.
- The row of each step says what was done in plain words: `ran`, `read`, `edited`, `created`,
  `searched the web for ...`, `subagent 1` with what it said below. Tool names stay in `--json`,
  in Ctrl-O and in permission rules. A command left running is `started` with a dot, not a tick.
- Notes of Rune are set in by two columns, without brackets, and a call that was not allowed says
  what was not done and why: `not changed: app.py. Plan mode only reads`.
- `/context`, `/goal` and the names of subagents use everyday words, and only one word for each
  thing.
- Tips are given after the work, never between a message and its answer, and no longer for keys
  that the row above the prompt names.
- Every list names its keys in one row under it, in one way: `↑↓ choose   enter switch   esc
  back`, with what else it can do between. While the model works the row says `esc stop   enter
  tell it now   tab send later`. A window too low for that row has the keys above the prompt.
- `/help` and `?` open one page: the first steps, the commands in five groups, then the keys,
  where `?` begins. Headings stand out, explanations are grey, and keys are written as the row
  above the prompt has them (`shift-tab`). `/help` while the model works opens the page too, where
  it filled the conversation.
- `/usage`, `/config` and `/sessions` do what they are called for (`/cost`, `/settings`,
  `/resume`) where they only told what to type. `/skills` lists the skills.
- `/settings` is a list, and Enter on an entry leads to where it is changed. `/statusline` shows
  its fields with ticks.
- The start says where Rune runs, which instruction files are read and what you did there last;
  the prompt says what you can write. Model, mode and folder stood there twice, with a tip and a
  session id nobody could use yet. The id is in `/status`, and the row above the prompt no longer
  repeats the folder; `statusline` brings it back.
- A plan stands in the conversation whole once; afterwards each step that was finished is one
  line, `✓ step 1 of 3: Read the code`. How far it is is said only under turns that had to do with
  it.
- The line under a turn has an empty line above it and says what one looks for: `1 file +1 -1 · 1
  of 4 tests failed · $0.04 · 1.6s`, a failure in the colour of errors. Tokens are in `/cost`.
  What was not verified has a `!` before it and wraps in a narrow window.
- `/undo` and `/redo` name the message they went back to, and `/undo` says that `/redo` brings it
  back.
- The list of `/resume` says how a session is only where it waits, works or ended badly.
- While a provider is asked again the row names it: `anthropic limits requests; again in 4s (3 of
  10)`.

### Fixed
- A home folder behind a link, as on systems where `/home` is one, keeps its private files. In a
  project that holds the home folder a key in it was read without a question. A private folder that
  is itself a link, such as `~/.ssh` into a folder of settings, is known by its real place too, and
  a rule that names the home folder as you write it holds.
- On macOS `rune ask` stops when nobody reads its output any more, as after `| head`. It went on
  and paid for every further request.
- What is said while the model works, such as `that is an API key, so it was not sent or kept`,
  stays for four seconds. The next frame took it away after a tenth of a second.
- `rune sessions prune --older-than 0` names every session, also one from just before the clock of
  the machine was set back.
- What an earlier session left unsent is no longer put in the prompt, where it was sent as one
  message with what you typed at the start. A line says what it was, and Up brings it back.
- A message you send while a `session_start` hook runs or `/mcp reconnect` connects a server is
  sent, whatever you type after it. It stayed in the prompt in one piece with the rest.
- What you typed, queued or sent as a correction while the model works is there again after the
  window was closed or Rune was ended. Only what stood in the prompt between two turns was kept.
- A `user_prompt` hook no longer freezes the terminal. A line says what is waited for, what you
  type is shown and sent afterwards, line by line, and Escape stops the hook and gives the message
  back unsent.
- `/mcp login` no longer freezes the terminal until the browser has answered or five minutes are
  over. The address stands under the prompt, you can go on typing, and Escape stops waiting.
- `alt-up edit queued` takes back a message that was queued in an earlier turn. It was shown and
  did nothing.
- While a `!` command or `/compact` runs, the row above the prompt names the keys that do something
  then, and `/compact` says that it is at work until it has ended. It looked idle after the first
  key.
- While a question waits for yes or no, the row above the prompt no longer names keys that do
  nothing then.
- A `!` command you stop is marked `interrupted` and keeps what it printed. One stopped in `/tasks` is
  named in its row.
- The reason shown under a command that failed is what failed. A test that passed stood there when
  its name had `error` or `not found` in it, and `10 errors` was passed over.
- A correction that came too late for the turn is sent as the next message. It went back into the
  prompt, where it grew together with what was being typed. When a turn fails while you type, your
  words stay alone in the prompt, and what was waiting is under Up.
- On a terminal with 16 colours errors, keywords and the bar before your messages are bright. They
  were hard to read with the colours of Windows.
- That an Enter became a line break is said until the next key, not for three seconds.
- Nothing of a list that is open stays above the prompt when the window gets narrower or lower, in
  terminals with the newer Windows console.
- `@file#1-20` in a message typed while the model works brings the lines along. They were left out.
- A wrong key for OpenRouter or Vercel is refused while you connect. Their lists of models are open to
  anybody, so it was accepted, and the first message failed.
- A proxy that does not answer is named, with the variable it comes from. Rune said that the
  provider could not be reached. `rune doctor` gives the advice for an unknown certificate and for a
  proxy that wants a password, and while Rune retries the row says who has the problem and which.
- `/model` with a wrong or shortened name no longer sets a model that does not exist. One match is
  taken, otherwise the list opens with the nearest name. An id nobody lists becomes the model of
  new sessions only after it has answered.
- Models of a gateway that lists its prices, such as OpenRouter, no longer show `unknown price`
  while nothing is published about them, and a spending limit counts them.
- A message typed while Rune starts, opens a session or waits for a hook is sent. On Windows it
  stood in the prompt with its Enter made a line break, elsewhere its Enter was dropped, and
  nothing was said. Where an Enter still becomes a line break, as at the end of a paste, a
  line says so.
- A `session_start` hook no longer holds the keyboard. You can type while it runs, and the
  first message waits for it.
- What you type with Enter while a `!` command or `/compact` runs is sent when that has ended. It
  was called a correction and then lay in the prompt.
- A line that begins with `!`, or a `#` note, typed while a turn runs is kept for after the turn
  and runs then. It went to the model as a correction.
- A command left running that ends by itself, such as a server that crashed, is told within a
  second, with its status and its last line, and the model hears of it with your next message.
  It counted as running until a key was pressed. `/tasks` shows what it printed last.
- A tool server that fails after the start or ends by itself is named at once, `/mcp` no longer
  calls it connected, and a branch changed in another window is in the status row.
- `/resume` and `rune -r` find every session. They knew the newest 50 and said "no match" for the
  rest. `/resume some words` opens the list with that search.
- A session opened by its id in another folder than its own no longer goes on there without a
  word. A terminal asks where; `rune ask` refuses it unless `--here` is given. The model is told of
  the new folder.
- After a project was renamed or moved, `rune -c` offers its last session. The session belongs to
  the new folder from then on, and `/undo` says why turns of the old one cannot be undone.
- A hook that fails says so in the conversation, once and then after 10, 100 and more failures. It
  was on the screen for a moment only, and its words spoke of permissions.
- `/mcp reconnect` no longer freezes the terminal while the server starts. What you type is shown
  and sent afterwards, and Escape stops waiting.
- `/mcp` lists a server added while the session is open, and `/mcp reconnect NAME` connects it where
  tools are found by search. `/reload` names servers and hooks it does not take up.
- A command you stop stays on the screen with what it printed last.
- The `@` list has a file made in another window when it opens again. It could be missing for 30
  seconds.
- What a command says about several things stands in lines of its own. After `/resume` two
  sentences had grown together; now it says `resumed "why is the build slow?" with MODEL, auto`
  and how to go back.
- A command that failed says how it ended (`exit 3`, in the colour of errors) and shows up to
  three lines of what it printed: the first that names an error, then the last ones, and how many
  more there are. It showed only the last line, which often said nothing. One that worked no
  longer says `exit 0`.
- Why a file could not be read or changed is told in full and in plain words, such as `outside
  this project; start Rune with --add-dir <folder> to allow it`. The reason stood behind a long
  path and was cut away.
- The cost under a turn counts everything the turn asked for, also what a reviewer of `auto` mode
  and subagents cost. It was lower than what the session's total rose by.
- The list of `/resume` said that Tab completes; it shows the sessions of all workspaces, and says
  so now.
- A command typed after `!` that fails is told once, not three times. Ctrl-X without a running
  subagent says so. An interrupted turn is called the same in the conversation and in Ctrl-O.
- A key typed behind "no, and say what to do instead" is not sent, not saved and not drawn, and
  one among other words is hidden there as it is in a message. The same holds for what you tell a
  running subagent and for a key alone behind a command or a `#`.
- An exported key goes only to its vendor. `rune connect anthropic --url ADDRESS` sent
  `ANTHROPIC_API_KEY` to that address, and so did `rune connect claude --url ADDRESS`, which now
  adds a server called `claude`. Rune asks first and names the key and the host; a script names
  the variable with `--key-env`. A saved key no longer follows a server to another address either.
- A server of your own can no longer be called `tavily`, `brave` or `default`. The key of the
  server went to the search service of that name with the next web search, and the key of the
  service to the server.
- Enter pressed by habit after pasting a key no longer sends it to the provider in use or to the
  first one of the list, and no longer deletes the key that worked. The question names the host,
  waits a moment before it takes an answer, and wants `y` and Enter where a saved key is deleted.
- The prices of a gateway that lists them for a million tokens, as some do, are read as that. They
  were taken for the price of one token, so a short message was said to cost hundreds of dollars
  and a spending limit ended the run after its first request. A price that no model can have is
  not believed.
- A question under the prompt takes a yes only when it is meant. While you connect, `y` inside a
  word you were typing answered it: a copy of a model was made, or a provider was removed with its
  key. Now a question waits for a moment without a key, a letter followed by another is text for
  your draft, and removing a provider wants `y` and Enter. The same holds for saving a rule,
  restoring files, sending a message again and every other question with yes and no.
- A permission for a command higher than the screen keeps the question, the reason and the
  dangerous part over its answers, and says how many lines stand above. Only the answers were left
  to see. A window too small for that offers no yes. A long run of spaces is shown by its length,
  as in `<2400 spaces>`, since it could push the rest of a line out of sight.
- A permission for `rm a; sudo rm a` says that a part runs as the administrator and marks it. A
  command that contained an earlier one as text was left out.
- A dangerous part of a command that goes on in the next line is marked in both. Nothing was
  marked, and nothing named it.
- A permission for a tool of a server shows every argument to its end. The seventh was only
  counted and a long one was cut, so a `DROP TABLE` could stand where nobody saw it. The task of a
  subagent, the files of a patch and what a file would hold are whole as well.
- "Every subagent of this session", given for one that only reads, no longer lets one start that
  may change files. What an answer covers stands in its row, and it covers no more: a command in
  the folder it was shown for, the files of a patch, the new name of a file. "Always allow" for a
  subagent or a tool of a server works now; its rule matched nothing.
- Text for a program that already runs is asked about as `Type this into a running command?` also
  when it is dangerous. It said `Run this?`, though the program can be a shell on another machine.
- "Give it another key" for a server of your own asks for the key alone. For the first server you
  connected it asked for the address again, with an empty field.
- A key typed where something else is asked for is not shown any more: behind `/connect NAME`, in
  the field for an address, in the lists of models and sessions, while a provider is asked, and in
  the errors of `rune connect`, which can be in a log. No list takes it for the name of a model,
  and an address with a key in it is refused in a shell too. `rune connect KEY` says that the key
  is in the history of your shell.
- Enter pressed once too often, or held, while a server is added no longer moves the session to
  it. The last question waits for a moment without an Enter, and the numbered one wants a `y`.
- Characters that are not seen, change the direction or look like a space are shown by their
  number on a permission, as in `<2060>`. Some of them were, but most went to the terminal as they
  are.
- The price a gateway lists is the one that is shown and counted, where an older one built into
  Rune or published elsewhere won before.
- On Windows Rune no longer says that only you can read the file with the keys. The file has the
  rights of its folder there.
- A server that takes the connection and stays silent is named, with the proxy before it, and
  `0.0.0.0`, which vLLM and others print when they start, is taken for this machine. A key that
  another window was given meanwhile is used before Rune asks for one. A key in a message is
  hidden in the history of the arrow up as well. Removing a server of your own removes its
  headers.
- An Enter that is still held after a message failed does not send it again and again.
- Without a git repository, `/undo confirm` no longer removes a file that another program had open
  while the model tried to change it. Rune took it for a file that had not been there. A call that
  failed leaves nothing to undo.
- Without a git repository, a file you saved is asked about by `/undo` also after the model has read
  it, and a file comes back when its folder is gone too.
- A file is put back whole or not at all: when the disk is full or Rune is killed meanwhile it holds
  what it held before, never a part of it.
- `/undo` asks before it replaces a file you saved after the turn had edited it, also when the turn
  ran a command. One command was enough for it to take back everything that had changed meanwhile,
  your work and that of another session in the same folder included. What only you or that session
  touched now stays.
- A folder that a command removes comes back with `/undo` when git ignores it, also with a link or a
  repository inside it or with more than 2,000 files, up to 5,000. Nothing was kept of such a
  folder, and `/undo` said that the workspace was restored. A repository inside is named and not
  kept.
- What undo will not bring back is said under the turn that removed it, with the reason.
- On Windows a link that a command removed no longer comes back as a folder of copies. It is named.
- `mv` and `cp` of files git ignores leave nothing behind after `/undo`, and `/undo` lists at most
  40 files.
- On Windows `/undo` puts back a file that may only be read, and it keeps that mark.
- A file that `/undo` could not put back, for one because another program had it open, is put back
  by the next `/undo`. That said that no turn had changed files. An undo that was cut off is
  finished the same way, and what is still not back is named again.
- `/undo` names files that a command changed in a repository inside the project or a submodule, and
  new files over 2 MiB, which it passed over while it said that the workspace was restored. After a
  script it says that what that did to files git ignores is not known.
- On Windows and macOS a file that the model calls by two spellings, `app.py` and `APP.py`, counts
  as one, and `/undo` no longer asks about it. A rename that only changes the case of a name is
  taken back.
- A session that was taken to another folder with `--here` and comes back can undo what it had done
  there. In the other folder `/diff` and `/undo` no longer take a file of the same name for its
  change.
- `/new`, `/fork` and `/resume` no longer stand still while a large project is stored for undo the
  first time, 23 seconds for 30,000 files. Where `/undo` has to wait for it, that is said and you
  can type.
- A project stays the same one for its sessions and checkpoints when only the case of its folder's
  name changes.
- `/undo` with a word it does not know shows how it is used. It went back at once.
- When git fails at the end of a turn, `/undo` asks about what changed. It could say that no turn
  had changed files.
- Without a git repository the model is told of an `/undo`. It went on from what it had written.

## 0.2.1

This release is worth installing soon: an API key pasted at the prompt of 0.2.0 could be sent
to the model as a message and saved with the session. Now it is kept out, and Enter uses it for
the provider. Connecting got easier in other ways too: a refused key can be given again on the
spot, a second server of your own no longer replaces the first, and exported keys are not copied
to disk. Permissions, questions and finished plans stand on one kind of card that says what
would be done. `/undo` also brings back files git ignores, and names what it cannot bring back.
`/quit` always quits. Ctrl-C works in `rune ask` on Windows.

### Added
- A finished plan asks whether to carry it out: Enter does, `a` and Enter does with a
  question before each command, Escape keeps planning, and what you type is what should be
  different.

### Changed
- An exported key is no longer copied into `credentials.json`. Rune reads it from its variable
  each time. If you connected a provider with an exported key before, the copy is still there:
  `rune auth logout NAME` removes it.
- After a refused key, Enter on the empty prompt asks for another one, and the message goes
  out again by itself.
- A key is found in what it was copied with: quotes, `export NAME=...`, `Bearer`.
- A session no longer says `connected` when nobody answered. It says why, keeps the key or the
  address you typed, and Enter tries again; Ctrl-S saves without a check.
- A server in your own network, such as `http://192.168.1.20:8000`, can be connected from
  inside a session, after a yes to a connection without encryption. `https://` may be left out.
- Adding a second provider with `/connect` no longer moves the session. Enter goes on with
  it, Escape stays.
- A server of your own gets a name, proposed from its address and changeable, so a second one
  no longer takes the place of the first with its address, key and model.
- `rune ask` with only an exported key says how to use it, `rune auth` lists such keys, and
  `--model provider::model` names the provider too.
- `rune connect claude` and `gpt` find their provider; for `aws`, `azure`, `vertex` and
  `copilot` there is a sentence on what works.
- A refused key is explained first and the provider's own words follow. Notes under the list of
  models are wrapped instead of cut.
- After a failure the mark in the list of providers stays on what you tried, and at the start it
  is on the provider that is configured.
- Where a key is asked for stands the page where one is made, and Ctrl-O opens it. A last row,
  `nothing yet`, names two ways to a model without a bill.
- What Rune asks you stands on a card with a coloured bar, above the status row: permissions,
  questions of the model and finished plans look alike and like nothing else. The first line
  says what would be done, a subagent's task and the whole address of a page are shown, and
  there is one set of keys.
- For a command with a dangerous part that part gives the reason and is marked, wherever it
  stands in the line.
- After an answer one line stays: the row of the call with `allowed by you`, or what was not
  done and what you said instead.
- A question of the model shows each answer with its meaning once, and afterwards the answer
  you chose.
- `/plan <task>` sends the task at once.
- That commands run without a sandbox on Windows is said once at the start, with the command
  that turns one on, and no longer in the middle of the work. `no sandbox` in the status row
  is no longer in the colour of a warning.

### Fixed
- An API key pasted at the prompt of a connected session was sent to the model as a message
  and written into the history and the session. It is now kept out, also while a turn runs, and
  Enter uses it for the provider.
- `rune ask` and a session in an editor sent a prompt that is an API key and nothing else to
  the model. They refuse it now, and say how to connect with it.
- A key of one provider pasted where another's is asked for was sent to the other one. It is
  not sent any more, and Enter connects the provider it belongs to.
- With `api_key_env` set for `chat_completions` and that variable missing, `OPENAI_API_KEY` was
  sent to the service instead.
- `rune connect NAME --url ADDRESS` asked for a key although the server needs none.
- A provider with an address of your own whose key was missing at the start was asked at its
  public address once you gave the key.
- In `ask` mode the model's question to you no longer asks first whether it may be asked.
- Where the connection was lost in the middle of an answer, a line says so instead of the two
  parts being glued together.
- The `@` menu finds a file made a moment ago in a small folder too. It sometimes said that
  nothing matched and looked again only after the next key.
- A turn that changed a file and ran the tests in one command is no longer told that no test
  ran.
- `/undo` no longer says that the workspace is restored when it is not. Files git ignores, files
  in a repository of their own and files over 2 MiB are in no checkpoint, and it left
  them changed without a word. It now puts them back too, `/redo` brings them forward again,
  also after `rune -c`, and one it cannot put back is named with the reason, to the model as
  well. The same holds for `/rewind`, `rune session restore` and editors.
- `auto` no longer says of a file in another repository that git ignores it, and names the file
  of the command it asks about.
- One minified line no longer fills the whole answer of a search: `grep_files` shows up to 300
  bytes of a line, around the first match, with the length of the line and where the match is.
- `rune ask` no longer ends without a word while a command it started still runs. The model is
  told once that the command ends with the run, so that it can wait; one that runs on is named
  on standard error and in `stopped_commands` of the JSON result.
- Ctrl-C in `rune ask` on Windows stops the run instead of killing it: exit code 130, the JSON
  result, how to go on with it, and its requests in `rune usage`. Closing the
  window stops it the same way.
- `/diff` shows a change in a file of up to 4 MiB, and lists one in a larger file. It said "no
  changes" when a file over 1 MiB kept its length. Files that no checkpoint holds are in it
  after `rune -c` too.
- `grep_files` searches UTF-16 files, which it passed over as binary, and finds words with
  letters such as `ö` in files of older Windows programs.
- `offset` and `limit`, which many models send to `read_file`, are taken as the first line and
  the number of lines instead of being dropped.
- A listing that found nothing no longer says "1 path".
- A tool server's answer in a form that is not of the protocol is an error, or read as text when
  it is plain text, and no longer an empty success.
- `rune ask` writes no escape codes to standard error in a pipe or with `TERM=dumb`.
- `rune ask` stops when whoever reads its output has left, as after `| head`, and ends with 1
  when its answer could not be written. With `--output-file` it goes on.
- `/exit` typed while a turn runs ends the session with the turn, as `/quit` does, and no longer
  goes to the model. `/settings`, `/login` and `/models` say that they wait for the turn, and a
  mistyped command is answered with the nearest one and stays in the prompt.
- `/quit` and `/exit` typed while a turn or a `!` command runs end the session also when that
  fails or is stopped. They stood in the prompt then and the session stayed open. What was not
  sent is in the prompt of the next session.

## 0.2.0

`rune` opens a session at once and lets you connect a provider from inside it: a key in your
shell, a model server on your machine, or a ChatGPT plan. `/model` goes on with another
provider's model in the same conversation. In `auto`, commands that undo can take back run
without a question, and undo gives back what a command did to your files. On Windows 11
commands can run in a sandbox, off until you turn it on. Runs can go on in the background,
secrets Rune recognizes are masked before a model sees them, and a conversation goes on
however long it gets. What the same work costs with Rune and with three other agents, and
where Rune loses, is measured run by run: https://rune.heyaadi.com/benchmarks.html

### Added

#### Providers and models

- `rune usage --by day`, `--by folder` and `--by session` say where the money went. A session
  stands there with its title. The ledger keeps the folder and the session from now on; an
  export leaves both out.
- Several accounts at one provider: `rune connect anthropic --as work` keeps a second key as
  `anthropic@work`, with the protocol, prices, helper models and prompt caching of the
  provider, which a second connection under a name of its own did not have. It works for a
  second ChatGPT plan too. The name works wherever a provider is named, saved sessions go on
  with their account, and `/cost` and `rune usage` keep the accounts apart. Rune never
  changes the account by itself.
- A project can ask to be worked on with one of your accounts, `account = "anthropic@work"`
  in `.rune.toml`. You are asked once, and it cannot bring a key, an address or a provider
  you did not connect.
- `/model provider::model` names a model of a certain connected provider.
- Running vLLM, SGLang and Jan servers are found and offered like Ollama and LM Studio, and
  Ollama is found where `OLLAMA_HOST` says. Another program on one of these ports is not
  taken for a model server any more.
- Subagents can run on a cheaper model, also at another connected provider:
  `child_model = "deepseek::deepseek-flash"`, with `child_effort`, as variables, as
  `--child-model` and `--child-effort`, in an agent profile of yours, or for one call. A
  child there uses that provider's own key, limits, prices and data policy. The agent is told
  what is worth handing over, the list of subagents, `/cost`, `rune usage` and `--json` name
  the model and provider, and a spending limit counts both. A provider that is not connected
  or a model it does not list is said before anything is sent. Nothing changes until you set it.
- `plan_model = "anthropic::claude-opus-5-5"` plans on one model and carries the plan out on
  another, also of another connected provider: what you send in plan mode goes there, and the
  first message after it goes back to the model you were on, in the same conversation. In
  editors too. Nothing changes until you set it.
- An editor that can run a sign-in in a terminal is offered it with a provider connected too,
  to add another one or replace a key.
- `data_policy = "no-retention"` or `"no-training"` under `[providers.openrouter]` or
  `[providers.vercel]` keeps every request, those of reviews, summaries and subagents too,
  with providers behind the gateway that do not keep it or do not train on it. Where nobody
  can be asked for that, it is refused rather than ignored.
- Continue with ChatGPT: with a Plus or Pro plan you can use Rune without an API key.
  Choose `chatgpt` in the list, sign in in the browser, and the session goes on. It works
  over SSH too, with the command that forwards the port. The plan covers the requests, so
  they show no price, and `--max-cost` says that it does not apply. An OpenAI API key can
  stay connected beside it.
- `rune` opens a session at once, without a provider too. Setting one up is a list under
  the prompt instead of a screen before it. What is already there comes first, and Enter
  alone takes it: providers whose API key is exported, naming the variable, and local model
  servers that are running. Nothing is sent to a provider before you pick it. A message
  typed before that is kept and sent once connected, and Escape leaves a working prompt
  instead of quitting. The numbered questions of `--accessible` start by themselves as well.
- `/model` lists the models of every connected provider, the ones used last first, with
  context window and price. Choosing another provider's model, or connecting one with
  `/connect`, continues the same conversation there; it used to ask for a restart. Left and
  right change the effort, and the last row adds a provider. It says when another model has
  to read the whole conversation again. A provider that is slow or down no longer holds up
  the list: its earlier models are shown and it is named. Anthropic's models are listed, in
  `rune models` too, and listings that come in pages, from Anthropic and Gemini, are read to
  the end.
- When a plan or usage limit is reached or credit is gone, the terminal says when the
  limit resets, if the provider did, opens the model list on your other connected
  providers and asks before it sends the same request there. `rune ask` names the command
  that goes on with the conversation, and an editor session points at its model list.
  A short rate limit is still waited out.
- When a provider refuses a request on policy grounds, Rune says so, with the category if
  one was sent, opens the model list and asks before it sends the same request to the
  model you pick. What the refused answer began to say is left out of that request. An
  editor session says it in the conversation, and a request refused before an answer began
  ends the prompt with the stop reason `refusal` as well, where it was an error before.
- Every preset has a default model, so connecting always ends with a model chosen
  and named: the one saved for that provider, the default if the account lists it,
  or the first listed model that can call tools.
- Rune asks Ollama, LM Studio, llama.cpp, vLLM and similar servers which window they
  loaded the model with, in `rune ask`, editors and subagents as well as in a session,
  and keeps every request inside it. Ollama cuts a longer prompt without a word: such
  a request is now compacted or stopped with a message saying how to get a longer
  window, never sent. A short window is mentioned once.
- `rune connect NAME --key-env VARIABLE` reads the key from a variable of any name, now and
  in later runs.
- `rune connect NAME --url URL` sets the address of a server without editing the
  configuration. A model server on another machine of your own network can be used over
  plain HTTP: `rune connect ollama --url http://192.168.1.20:11434/v1`. Rune warns that
  your key and your code travel unencrypted and asks first, or takes `--plain-http` as the
  answer. Only for a private address, and only for that connection; otherwise it stays
  refused.
- Prices and context windows of the models Rune starts on are built in, so the first
  run knows them: the status row shows a cost, and `rune ask --max-cost` works on a
  new machine, without a network too. For another model it downloads the price list first,
  where it refused to run without one.
- OpenRouter, Vercel AI Gateway and OpenCode Zen get a session header, so a conversation
  stays with the upstream provider that holds its prompt cache. It names the session rather than the process, for OpenCode Go too: an
  editor's sessions no longer share one, and a resumed session keeps its own. Prompt caching
  is switched on for Claude, Qwen and MiniMax models behind Vercel AI Gateway, and for the
  Qwen models OpenRouter caches only on request. What OpenRouter and OpenCode say they
  charged is the cost Rune shows, records and holds `--max-cost` to, instead of an estimate,
  also before a price list has been fetched.
- `rune config set models.<provider>.context_window 128000` gives the model of that provider
  its window, and `get` and `unset` take the key too. `128k`, `0` and `128` are refused with
  how to write it. `rune config set context_window` says which key to use.

#### What commands may do

- `network_hosts` in the user configuration names the hosts sandboxed commands may
  reach, so `npm install` or `cargo build` works while everything else stays closed:
  names, `*.example.com`, addresses, ports, and `npm`, `cargo`, `pip` and `go` for their
  registries. A refused host is named in the result, and a session asks you about it,
  once or for the session. A listed name cannot lead to this machine or your private
  network. Linux, macOS and the Windows sandbox hold commands to it; without a sandbox
  they are refused. `rune sandbox explain` and `rune doctor` show it.
- A sandbox for commands on Windows, for those who choose it: with
  `sandbox = "windows"` a mistaken command cannot write or delete outside the
  project, read credentials or, unless allowed, use the network. It needs a recent
  Windows 11 and is tried out once per run; a command it cannot hold is refused, never
  run without it. The model can ask you to let one command out, and only your yes
  does. `rune sandbox explain` and `rune doctor` say what it does not protect.
- Secrets are replaced by a mark that names them before they reach a model, the session
  log or an export: keys of known services, private keys, and the values your `.env` files
  and environment call secret. An edit puts the value back where the file has it.
  `mask_secrets = false` turns it off.
- One list of private files is kept to everywhere: the permission rules, the safety
  reviewer, the search and diff tools, checkpoints and the command sandbox. `private_files`
  in the user configuration adds files and folders to it. The sandbox
  now also hides `~/.npmrc`, `~/.pypirc`, Cargo credentials, `~/.vault-token`,
  `~/.password-store` and all of `~/.kube`; reading Rune's own stored keys and
  configuration asks; `ls ~/.ssh` and `Get-Content ~/.ssh/id_rsa` ask, as `cat` did;
  a search or a diff leaves private files out, and so does a checkpoint.
- The model is told your `deny` rules when a session starts, with what a narrower rule
  still allows, so it no longer spends calls on what you refuse. `rune prompt --show`
  prints the list; it is sent to your provider like the rest of the instructions.
- `rune permissions --explain shell:'...'` says what `auto` mode does with a command no
  rule decides: runs it, asks you or has it reviewed, and why. `--json` has it in `auto`.
- `sandbox_expose` leaves the socket of a host service, such as `/run/docker.sock`,
  reachable from the Linux sandbox, which now covers such sockets.

#### Sessions

- `/diff` is a review: the changed files in the order worth reading, each with why it comes
  there, from scripts and dependencies to lock files, which stay closed. `c` comments on a
  line or a file, and leaving puts the comments in your prompt, each with its place and the
  line, to change and send. A file you closed stays closed until it changes again.
- A terminal that shows what its programs are doing (OSC 7501: kitty, iTerm2, tmux 3.9)
  marks the session that works, waits for your approval or answer, is done, or failed.
  Rune tells only a terminal that says it understands. In a pane of Herdr the state is
  told as well, with the command that brings the session back. `terminal_status = false`
  turns it off, and `rune doctor` says what is used.
- `rune sessions` and the list of `/resume` say what each session is doing: waiting for
  you, with its question, working, failed, with the reason, stopped or done, whether a
  terminal, `rune ask`, `rune review` or an editor runs it, and for how long. Those that wait
  for you come first, and one waiting in another folder is mentioned. The open list keeps
  itself current, and picking a session that is open elsewhere says where, instead of failing
  on its lock after two seconds. A session whose process was killed never shows as working.
  `rune sessions` prints this in place of the turn count and last time of use, and `--all`
  adds the folder. `--json` still has both and adds `state`, `asks`, `reason`, `since`,
  `open_in`, `pid` and `folder`.
- A session says under each answer that changed files what the result rests on, such as
  "verified: `cargo test` passed after the last change" or "not verified: nothing checked
  src/a.py after it changed", where it used to say `verified` or `unverified` alone.
  Editors are told as well, and programs get it with the answer. `verification` can be
  `unknown`: a command may have changed files that were not seen, because the workspace is
  not a git repository or is too large to compare.
- `/rewind` can take back the files alone, and by number too: `/rewind <n>
  [conversation|files|both]`, also in sessions without a full screen. The list says which
  messages led to changed files, files changed outside the session are named before
  anything is replaced, and `/redo` brings the files back. It works for a message whose
  turn changed no file, too.
- `/btw <question>` in a session asks something on the side, also while a turn runs. The
  answer sees the whole conversation and leaves nothing in it, for one short request that
  reads the provider's cache.
- `rune session delete <id>` removes one saved session; `--dry-run` only names it.
  `rune session restore <session> --checkpoint <id>` goes back to one checkpoint, such
  as the one Rune takes just before a command that removes files, and `--json` gives each
  change an `action`, `delete` or `restore`: what the restore does to the file.
- In a terminal that brings programs back after its own restart (the Program Resume
  Protocol, OSC 7577), a session comes back too, with the options it was started with.

#### Scripts and CI

- `rune "fix the bug"` starts a session with that prompt, and `rune -p "..."`
  prints one answer, as `rune ask` does. `rune update` is another name for
  `rune upgrade`.
- `rune ask --resume <id|last> "..."` sends a prompt to a saved session and prints the
  answer; `-c` means the latest session of this directory, so `rune -p "..." -c` works
  too. The run goes on with the instructions, tools and prompt cache of the session,
  whichever of `rune ask`, the terminal or an editor it came from, and is added to its
  log. A session that is open elsewhere is refused.
- `rune ask --background "..."` starts a run that goes on without the terminal, also when
  that is closed, and returns at once with its session. It has the settings, permissions
  and limits of the same `rune ask`, and what needs a yes is refused as there.
  `rune session output <id>` prints what it said, `rune sessions stop <id>` or ctrl-x in
  the list of `/resume` ends a run with every command it started, and once at rest it
  opens like any other session.
- `rune ask --output-schema <file>` makes the final answer JSON that matches a JSON
  Schema. Providers that can enforce a schema are asked to, and Rune checks the answer
  either way, with one retry that says what is wrong. `--json` holds the answer as
  `structured_output`; one that still does not match exits 4, with `schema_errors`.
  `--output-file <path>` writes the final answer to a file as well, with or without a schema.
- `rune review` can look at more than pending changes: `--base <ref>` and
  `--branch <name>` for a branch, `--commit <rev>`, `--staged`, and `--pr <number>` for a
  pull request on GitHub when `gh` is installed. It takes the limits, `--output-schema`
  and `--output-file` of `rune ask`, and still changes nothing.
- `rune run <name> [arguments]` runs a custom command and prints the answer, with every
  flag of `rune ask`. `rune ask "/name arguments"` works too; the text was sent
  unexpanded before.
- Each entry of `tool_calls` in `rune ask --json` also has the call's `id`, its `target`
  with secrets masked, `duration_ms`, and the `exit_code` of a command.

#### Subagents

- Subagents that change files. With `write: true` a child works in a private copy of
  the project, uncommitted work included, so several can work at once without
  disturbing each other or you. Its changes come back together when it is done, count
  like any other edit and are taken back by undo. If the project changed the same
  files meanwhile, nothing is brought back and the result names the files and where the
  child's version is, and `rune doctor` lists what was left behind. Without `write` a
  child still only reads. It needs a git repository with a commit.
- An earlier subagent can be given another task with `continue: "child-1"`. It goes on
  from its whole conversation, and one whose changes could not be brought back works on
  in its copy, with the project's version of each file beside its own. Asked with
  `write: false` it only answers, and its unfinished changes stay in the copy.
- Subagents can work in the background. With `background: true` the call returns at
  once and the agent goes on; the result reaches it before its next request, and
  changes come back at that moment. A turn waits for the children it left running, and
  one that ends for another reason stops them, says so and keeps what they changed.

#### Tools and servers

- `rune mcp add <name> <url>` and `rune mcp add <name> -- <command> [args...]` declare
  an MCP server in your configuration, and `rune mcp remove <name>` takes it out. Only
  the lines of that server change.
- `web_search` can use your own key for a search service: `rune connect brave` or
  `rune connect tavily` stores one, or export `BRAVE_API_KEY` or `TAVILY_API_KEY`.
  `rune auth logout <service>` removes it, and `rune doctor` shows which is used.
- An edit that leaves a file with a syntax error says so in its own result, with the line,
  so the model can repair it in the same step. JSON and TOML are parsed by Rune; Python,
  JavaScript, Rust and shell scripts by `python3`, `node`, `rustfmt` and `bash` when they
  are installed. Nothing is run, fetched or added when the file is fine.
- `read_file` shows UTF-16 files and files in an older code page as text, and `edit_file`,
  `write_file` and `apply_patch` change them in their own encoding. They were refused.
- The model waits less for commands. `shell` `interact` takes `until: "exit"` to wait for a
  running command to end however much it prints meanwhile, instead of returning at its next
  output, so a long build costs one call rather than one per burst of output. A command left
  running as a shell session that ends while nothing waits on it is announced to the model
  once, after its next tool result, with how much of its output is unread.
- MCP servers that speak only the protocol revision 2026-07-28, which has no handshake, work,
  over stdio and HTTP, with progress, jobs and logins. There is nothing to configure: servers of
  the older kind start as before, with the same requests, and a server found to be of the new
  kind is remembered and started with a single request from then on.
- A long call to an MCP server shows what the server says of its progress, such as
  `3 of 10: Reading pages`, under its row in the terminal, as an update of the tool call in
  an editor, and as a `tool_progress` record of `rune ask --jsonl`. Such a call may take
  longer than `mcp_operation_timeout_ms`, up to the new `mcp_call_limit_ms`, one hour.
- A tool that an MCP server runs as a job is followed until the job ends, and its result is
  the result of the call. Such tools could not be called at all where the server insists on
  it. Escape ends the job at the server, and a job lost with its server is said to be lost.

#### Editors and libraries

- An editor can show the models, efforts and modes before a session is opened
  (`session/options`) and start or reopen one with those it chose (`configOptions`), in
  one step.
- While a long conversation is summarized, an editor that can show it (`session.compaction`)
  is told so with `compaction_update`. It showed nothing for as long as that took.
- An editor can rename a session (`session/set_title`), an open one as well as a saved one,
  and `rune sessions` shows that name. It can withdraw a prompt with `$/cancel_request`,
  also one that still waits, and closing a session twice is no error.
- The model can ask the user a question in an editor or application that shows forms, such
  as T3 Code and Zed, and waits for the answer. It could only do that in the terminal.
- An application can delete a session, so one it opened just to read the models does not
  stay in `rune sessions`, and can give a session more folders than one.
- A page on using Rune from T3 Code, Paseo and Zed, also from a phone.
- An editor or an application is told what each turn used: input, output, cached and
  reasoning tokens in the answer to the prompt, with those of subagents and helpers. A
  count the provider did not give stays absent. A turn that was stopped or failed reports
  its tokens or its cost as well.
- An editor's model list has the models of every connected provider, the ones used last
  first, and choosing one of another provider continues the same conversation there. A
  session opened again goes on with the provider it was on.
- Editor sessions report what the session cost, in `usage_update` and in
  `_rune/session/state`.
- In the Rust SDK `Agent::with_effort`, `with_max_output_tokens` and `with_temperature`
  choose how the model answers, and requests are shaped for the model: a thinking model
  gets its thinking back, and one that takes an effort is not sent a budget it refuses.
- The C library takes `allowUnsandboxed` and `limits` when it is opened, so a program can
  bound the steps of a turn or refuse commands that no sandbox holds.

#### Before and after installing

- A page in the documentation, Trust, says what Rune does without asking you: what runs, what
  is sent and where, and how to turn it off. Each line of it is held by a test.
- `examples/first-fix` is a small project with one failing test, with what to type and what
  you see, for trying Rune before you let it into a project of your own.
- The README and the site say when they describe a version that is not released yet, and
  link to the README of the one the installer gives.
- Each release carries `package-manifests.tar.gz`: the files for Scoop, winget, npm and the
  editors' agent list, made from its own checksums. Its text begins with what is new.
- CONTRIBUTING.md, and forms for reporting a bug or a provider that does not work.

### Changed

#### The `auto` mode

- A command that removes, moves or overwrites project files runs without
  a question when a checkpoint holds each file exactly as it is. Ignored and large files,
  `.git`, protected files, links and anything outside the project still ask, and the refusal
  says why, such as the file no checkpoint holds. `rune ask` takes a checkpoint by itself
  before the first such command and prints how to go back. `chmod +x` on a project file and
  `kill` of a process the session started run without a question, and so do, where the
  platform sandbox is confirmed for the command, those that only add to the project
  (`mkdir`, `git add`, `git commit`, formatters).
- The safety reviewer is asked about harm only: whether an action would destroy
  something for good, send private data out, change something outside the project, or follow
  instructions that did not come from you. It used to be told to hold anything uncertain,
  and held harmless commands over style, git steps that keep your work, such as a rebase, and
  discarding changes when you had asked for exactly that. It gets the tool, its complete
  arguments, the project directory, your own messages of the turn and, as background and not
  as permission, what you wrote in the last few turns, and a clearance covers exactly that
  call. It was sent only a command, a path or a domain, and for MCP tools, skills, subagents
  and `stop` only the tool's name, so it refused what it could not judge and could clear a
  fetch or a write it had not seen.
- Loading a discovered skill, stopping a command the session
  started, starting a subagent and fetching an address exactly as you wrote it no
  longer wait for a review. A rule you wrote to be asked still applies.
- `sed` and `awk` count as reading when their program only prints, and so
  does a reading command behind `NAME=value` or `timeout`.
- `docker push` and `kubectl delete` are never cleared by the safety reviewer alone; you
  are asked. So is a removal behind `NAME=value` or `timeout`.

#### Connecting and models

- When a provider refuses a request, the hint names the real problem: no key, a
  wrong key, a plan or billing that is not active, no credit, or no access to the
  model. Every refusal used to say to store a new key. `rune doctor` follows the
  same words. In `--json`, `error_code` is now `limit_exceeded` for a plan or
  credit refused with status 401 or 403, and `not_found` for a model the key may not use.
- `rune connect` checks that the endpoint answers before it saves anything, with
  `--json` too. If nothing answers it says so and exits 1; `--offline` still saves a
  connection unchecked. It asks which model to use only for a server without a
  default model that lists several, and a name that is not a preset gets the closest ones
  suggested instead of a question about an endpoint. The list describes what you have, such
  as "a Claude API key", rather than the protocol a provider speaks. It starts with seven
  common providers, and `more` shows the rest.
- Each model family has one list of reasoning levels. A level the model does not
  take is changed with a notice, in `rune ask` too, instead of silently: `none` and
  `max` were sent to GPT models as `low` and `xhigh`, and Gemini, GLM and others
  merged levels without a word. GPT models that take `none` or `max` now get them,
  and GLM 5.2 and later get the level you choose.
- Choosing a model whose window is smaller than the conversation, of another provider too,
  shortens the conversation first, with the model that held it until then and at its
  price. The new model used to summarize what was left once it had been cut to fit.
- `rune capabilities` reports the selected model rather than the protocol: its own
  effort levels, and `images: false` for a model images are not sent to. `scope` is
  now `model`.

#### Everything else

- A long history of sessions costs little: `rune sessions`, `/resume` and `rune -c` read a
  small file beside each session, where they read every session whole. With 1,000 sessions
  of 140 KB a list takes under 0.1 s in place of 0.8. The first one after an update still
  reads the older sessions and takes about a second. An editor that lists sessions gains
  as much. A session that goes on is read once instead of three or four times.
- `rune sessions --search` stops when a page is full, reads several sessions at once and
  skips what tools returned: a search through 1,000 sessions takes 0.2 s in place of 0.7.
- A streamed answer is saved as it arrives without waiting for the disk after every piece,
  which held up a fast model. It is still there when Rune is killed.
- On Windows the checkpoint of a turn, and the look at what a command changed, no longer ask
  for every file of a repository one by one: 0.2 s in place of 2.8 with 100,000 files.
- `/undo` in a repository of 100,000 files takes one second in place of four. It asks git for
  the files it puts back instead of all of them.
- A word that is not a command is answered with the nearest one, or with what does
  the job: `rune aks hi` suggests `rune ask`, and `rune undo` says how to go back.
  It is never sent to a model. A misspelled flag is answered the same way.
- MCP servers start side by side in the background, and the first prompt no longer
  waits for a slow one. The tools a server listed last time are offered at once and a
  call to one waits for the server. For a server never seen before, a session waits up
  to two seconds; if it needs longer, its tools are found with `capability_search` in
  that session. Required servers, and all servers with `mcp_tools = "eager"`, are
  still waited for. A server that fails after the start is reported when it does, and
  `/mcp` shows which are still starting.
- The first checkpoint of a large project is much faster: what git tracks is taken over
  from the project's repository, read only, and the rest is stored in one pack. With 20,000
  files on Windows it takes between one and two seconds. Before git has packed its objects
  it takes longer, 15 seconds with 100,000 files, and took 50. A session starts it as it
  opens. A home folder or a whole drive gets none.
- Tool results are shorter, and every later request carries them again. A file that
  was written, edited or renamed is named from the workspace, in full only outside it;
  command output ends its lines with a line feed alone and keeps only the last state
  of a progress line that was redrawn over itself.
- An approval in an editor or an application waits for the person, not for two minutes, so
  it can be answered from a phone after lunch. `rune sessions` lists the session as waiting
  meanwhile. With `acp_permission_timeout_ms` set, a request nobody answers in time is
  refused and the model goes on with that; it ended the turn with an error before.
- In an editor session (`rune acp`), images attached to a prompt stay in the
  conversation for later prompts instead of being dropped after the turn, so
  every request extends the one before it and the provider's prompt cache is
  not invalidated from the image onward. A session keeps up to 64 MiB of image
  bytes in memory; the session log still holds only text.
- An error for something too large now says by how much, such as "`content`
  holds 5000 bytes, 904 over the limit of 4096", so the model knows how much to
  cut. Limits on a number of things (questions, edits, plan steps, tool calls,
  servers) count them in their own unit; they used to be reported as bytes.
- The static Linux binaries are about 1.4 MiB smaller, with nothing taken out that a
  release build uses. The size on the site is now that of the binary people download,
  written there by the build that measured it, and each release lists the size of
  every binary.
- The first screens say less and say it plainly. The session id comes last in the
  opening. The status row says `ctx 1%` and `no sandbox`, and `/context` and `/status`
  say how the first is known and what the second means. `/help` begins with the six
  things to know first, and what does not fit a row goes on under its own column.
- A question about a command shows a path as it was written, with single backslashes,
  names the folder only when it is not the project, and gives its reason in ordinary
  words: `cannot be undone here: this folder is not a git repository`, `publishes your
  commits`, `a second model looked at it: ...`. After you deny it there is no second
  line about it.
- Opened in your home folder or at the root of a drive, a session says in one line that
  everything in it counts as the project.
- A change to nothing but prose or lock files asks for no check and is not called
  unverified. It cost one more request and a second answer.
- `/goal --budget` and `--judge` go in either order. A turn that ends by itself short of
  its goal says so with the reason, in the words of `rune ask`, and `/goal` without
  `--judge` names it once.
- A setting that is a table, such as a server under `mcp_servers`, is refused when it is
  written as a list, `db = []`. An empty list used to pass for a table without entries.

### Fixed

#### Installing

- The install scripts no longer replace another program called `rune`. They stop, change
  nothing and say how to go on: another folder with `--dir` or `RUNE_INSTALL_DIR`, or
  `--force` (`RUNE_INSTALL_FORCE=1` in PowerShell). One elsewhere on `PATH` is named.
- On macOS with zsh, and with bash, `install.sh` named `~/.profile` as the file to change,
  which those shells do not read in a new terminal, so `rune` stayed "command not found".
  It names the file they read.
- Windows 11 on ARM gets the x64 program, which Windows runs in emulation, and a line that
  says so, instead of "no release for Windows ARM64".
- The examples of the GitHub action named a model several generations old and followed
  `main`. They name the model Rune starts on and a release.

#### Safety

- `rune config set provider b` left the address of the provider before in the settings, and
  the next message sent the key of `b` there. The address and the key variable now become
  those `b` was connected with, or go, and the command says so.
- `RUNE_PROVIDER=b` no longer sends the key of `b` to the address the settings file gives for
  another provider. Address and key variable are those `b` was connected with.
- Typing on while a command asked for approval could approve it: after a moment the next
  letter counted as the answer, and an `a` in a word allowed it for the session. A request
  now waits until you stop typing, what you type stays in your message, and a letter with
  another one right behind it is never an answer. The transcript says `allowed once` or
  `allowed for this session`, as it says `denied`.
- Started in the home folder, Rune changed `.zshrc`, `.gitconfig`, a PowerShell profile and
  the like without a question, as if they were files of a project. What a shell or a login
  starts is now asked about or reviewed, as git hooks and CI workflows are.
- `cat < ~/.netrc` and other commands that read a private file through a redirection ran in
  `auto` mode without a question. They are judged like `cat ~/.netrc`.
- A tool call that a model only quoted in its answer was run, and the answer was lost. A
  file or a page with such text in it was enough. Calls written as text are now taken for
  calls only from a server of your own, where they are meant for one whose parser does not
  match the model, and only when the answer ends with them. One in a code block, followed
  by anything, or repeated from what the model was given to read stays part of the answer,
  which you see whole. Where it could be either, the model is asked which it was.
- Without a sandbox, `git status`, `git diff`, `git log` and `git show` in `auto` mode
  started programs that the settings of the repository itself name, such as a file monitor,
  another diff program, a filter or a hook, and so did `rune review`. A folder that was
  unpacked or shared can bring such settings along. These commands now go to the safety
  reviewer, which is told what would start, and `rune review` starts none. What you set for
  yourself, and what Git LFS writes into a repository, changes nothing.
- In an editor a custom command that came with the project spoke to the safety reviewer
  in your name, and so did a file you attached and what a `user_prompt` hook added, there
  and elsewhere. The reviewer is now told only what you wrote, also when the turn is
  continued later.
- The secrets of a `.env` file in a subfolder were sent after `cd api && cat .env`, with
  `find`, in a `git diff` and from a command left running. They are masked now.
- `rune review` sent changes to files on your `private_files` list. They are left out, in
  a pull request too, and it says how many files that were.
- A `.env` file attached in an editor is masked before it is sent and saved.
- In the Windows sandbox a command of one project could change the npm, pnpm and cargo
  settings that the next project's commands obey.
- A `user_prompt` hook and the `prompt` record of `rune ask --jsonl` got a key in your
  message as you typed it. They get it masked.
- A `deny` rule you or a project wrote holds in `full-access` too, for every tool, in
  `rune ask`, subagents, editor sessions and `!` commands. That mode ran the call anyway.
  Built-in rules and `ask` rules still do not interrupt it. The model is told these refusals
  there as well, and `rune permissions --explain` says what happens.
- `rune projects reject` takes back everything an approval gave: hooks and `allow` rules
  stayed in force. A project rejected with an earlier version has lost them too.
- A command tool or an agent profile a repository adds or changes after you approved the
  project needs a new approval, as its hooks, rules and MCP servers did. A session, `rune
  ask` and `rune doctor` name what is left out, and `rune projects status` and `approve` show
  what each would run, MCP servers too. A project approved before this version needs `rune projects approve`
  once more for its tools, which is said at the start.
- No built-in rule lets a command read around in your home directory any more where no
  sandbox hides your keys: `grep -r key ~`, `cat ~/.*/credentials` or `cat ../other/.env`
  asks, or is reviewed in `auto` mode. The same goes for `git diff`, `git show` and
  `git log -p` when `private_files` names something in the project.
- In PowerShell and `cmd.exe` a built-in rule covers only lines the shell splits as Rune
  does. A quote after a backslash could hide a second command from the rules.
- `fd -x`, `sort -uo`, `rg --hostname-bin`, `git ls-remote --upload-pack` and shortened
  options such as `git diff --outp` no longer count as reading, a variable Rune does not
  know in front of a command is no longer passed over, and `prettier` is reviewed, since
  its configuration can be a program.
- A key is not sent on when an endpoint answers with a redirect. The request fails and
  says to set `base_url` to the address the provider documents.
- An address given with `RUNE_BASE_URL` is used for that run alone. It was remembered, so
  a later run could send the provider's stored key there.
- One permission rule that could not be read, such as a misspelled `decision`,
  dropped the whole configuration file, so a command denied by another rule in it
  was allowed. Rules are now read one at a time, and a mistake never loosens
  anything: an unreadable decision asks, a `deny` keeps denying, and an `allow`
  with an unknown key is ignored.
- In a terminal session in `auto` mode the reviewer alone could clear `rm`, `sudo` or `git
  push`. You are asked now. An action it held was refused without a word to you; it now shows
  the approval prompt with the reviewer's reason, while `rune ask` still refuses it. When a
  removal or another command only you may approve held a line of several commands, the refusal
  blamed a different one. It names the right one.
- Connecting a second provider saved the first one's model for it, and kept
  `api_key_env`, so the first provider's key could be sent to the second.
- In an editor connection, one session could read, give input to or stop a
  shell command another session had left running, and its error for an unknown
  session listed the other sessions' commands. Each session now reaches only
  its own.
- A `pre_tool` hook that printed nothing refused every call, although an empty reply
  is documented as "go on". Exit status 2 now refuses a call or a prompt with the
  reason the hook wrote, and the error of a hook that breaks says what it printed.
- `rune`, `rune ask`, `rune review` and `rune acp` say on standard error which
  settings they did not understand. Only `rune doctor` and `rune status --json`
  used to.
- Session exports, hook payloads and crash messages replaced every git commit
  hash and SHA-256 digest with `[redacted]`, taking them for keys. Forty and
  sixty-four digit lowercase hexadecimal names are now kept; keys found by
  prefix, by name or header, by their shape (32 hexadecimal digits included),
  and the configured credentials themselves are still redacted.

#### What providers send and are sent

- On Mistral the first piece of every answer was lost, and an answer of one word was lost
  whole, because models that think send the start of an answer inside a list. It is read,
  the thinking is shown, and it goes back with the conversation as Mistral asks.
- What Grok thinks was not counted, so a run could be shown, and held to `--max-cost` and
  `/budget`, at a tenth of its price. It is counted, and where the answer says what was
  charged, that is the cost.
- `--fast` was shown at the ordinary price. It has its own, twice that for most models,
  unless OpenAI answered in the ordinary tier, as it can under load.
- An answer that Z.ai or DeepSeek broke off was taken for a finished one, with half a
  sentence and exit code 0. It is asked for again, and one Z.ai stopped as sensitive is
  reported as refused.
- Claude through OpenRouter paid the full price again for every tool result at each step,
  as long as it called tools without a word in between. The cache now moves on with them,
  for the Qwen and DeepSeek models that need markers there too.
- Kimi and Mistral are sent the key they ask for to find a conversation in their cache
  again.
- The summary of a long conversation and `/btw` were sent at a lower effort, for which
  Gemini, Kimi, GPT and every model behind OpenRouter read the whole conversation again at
  the full price. They keep the effort there and are read from the cache. A conversation
  on an endpoint whose window is not known is summarized from the cache as well.
- Going on with Gemini in the middle of a turn that another model began, as Rune offers
  when a limit is reached, sent something Google refuses. It sends what Google asks for.
- What a GPT model thinks after it has spoken goes back in its place, and its words with
  the note that they were a remark or the answer. OpenAI drops reasoning whose place has
  changed from GPT-6.2 on, and can take a remark without the note for the answer.
- Qwen models and local servers get back what the model thought, in the field it came in, as
  Alibaba, Ollama and llama.cpp document it. `reasoning_replay = "none"` under
  `[providers.<name>.compat]` turns it off for a server that refuses it.
- In `auto` mode a model that cannot stop thinking, such as Kimi K3, GLM-5.3 or MiniMax
  M3.1, could use up the 200 tokens of a safety review before it decided, and the action
  was held. It has room to think now, and a review that ran out of it is asked once more
  with more. The same goes for the description of an image.
- More of the efforts that exist can be chosen: low, medium and high on Mistral Large 4,
  none and high on Mistral Small 4 and Medium 3.5, low, high and xhigh on Qwen4 at
  Alibaba, all five of Kimi K3.2 Flash, and low, medium and high on llama.cpp.
- Z.ai's weekly limit was asked again ten times and is now taken for the limit it is, a
  conversation Kimi finds too long is summarized instead of given up, and Z.ai is no
  longer sent a tool choice it does not take.
- On GPT-6 Sol and Luna, GPT-6.1 Sol and Terra and GPT-6.3 Astra `/effort` begins with
  your next message and no longer makes OpenAI read the whole conversation again. With
  other models where it does, `/effort` says so, as it did for Claude.

#### Costs and limits

- `/effort` in a conversation with a recent Claude model no longer pays for all of it again.
  At Anthropic's own address the new level is said inside the conversation, from your next
  message on, and what the provider has cached stays in use, after a resume too. Where a
  change still costs that, `/effort` says so. `effort_in_messages` under
  `[providers.<name>.compat]` turns it on for a gateway, or off.
- A command is sent to the model once, in its call, and no longer a second time at the top of
  what it printed.
- A file that a command has just printed whole counts as read, so writing over it is not
  refused and paid for twice. A list of edits that a model writes half as JSON
  runs as what it says, and one replacement that changes nothing does not stop the others. In
  200 benchmark runs on a small model these three were 14% of the cost.
- A model that is reminded of an existing test it changed keeps the tests it added.
- The model is told a test command that can work: `python3` where there is no `python`, the
  project's own `.venv`, `unittest` where no test names pytest, `uv run pytest` with a
  `uv.lock`, and `node --test` for a package without a test script. It was
  `python -m pytest` for every folder with a `test_*.py`, and 96 of 105 benchmark runs on
  Python projects tried a pytest that was not there.
- A model that changes files, runs the tests and takes a look of its own in one command is no
  longer sent back to run the tests again. A script in the temporary folder, code handed to an
  interpreter or the removal of either after the tests was taken for a change nobody checked.
- A turn whose last check passed but ran a part of the suite is not sent back to run the
  rest. In 217 benchmark runs that never changed anything and was 5% of the cost. The line
  under the answer says that only a part ran, as before.
- `/cost` counted a turn as one request, however many it made. It now shows turns and
  requests apart, also in a session opened again, and agrees with `rune usage`.
- Some models charge more once a prompt passes a size, five times as much over 100,000
  tokens for one of them. Rune showed the ordinary price, and `--max-cost` and
  `session_spend_cents` stopped late. Each request is now priced by its own size, in
  every place a cost is shown or held to a limit. What was recorded before stays as it is.
- A cost that is not known is called unknown. The status row could show `$0.0000`
  and `/cost` only what the reviewer spent, because requests made before the price
  list arrived were left out. They are now priced when it arrives, in `/cost`, the
  spending limits and `rune usage`; until then `/cost` says `cost unknown` or
  `at least`, and `unpriced_requests` counts them in `rune ask --json` and
  `rune usage --json`. `cost_usd` is left out when any part of it is unknown.
- `rune usage` left out what `rune ask`, `rune review`, `rune bench` and editor sessions
  spent on the main model, and the cost of subagents. A turn that failed or was stopped
  was missing there and in `/cost`.
- `session_spend_cents` holds in editor sessions too. It was read and never applied.
  A subagent checks the spending limit, `--max-cost` and `session_spend_cents`, before
  each of its requests; one could go three times over it. A subagent on a model of its
  own is priced as that model. Requests of subagents were missing from a session's cost, and
  switching models with the model key or an agent profile lost the new model's prices.
- After a rewind or `/resume`, `session_spend_cents` and `/budget` forgot what had been
  spent, so a limit could be passed again and again. It now counts the sessions you reach
  that way together. After `/new` it starts again, as its message says; it went on refusing.
  `/cost` shows the session on screen, with the price of what is left after a rewind.
- A request that failed or was stopped after the provider had reported what it used cost
  nothing in `/cost`, `rune usage` and the limits. It is counted now.
- A session opened again had lost what its stopped and failed turns used, and in
  `rune ask` and editor sessions what its subagents used.
- An answer to `/btw` that arrives after the session moved to another provider is
  counted and priced at the provider that gave it, not at the new one.
- With GPT-6.2 and later, OpenAI's documentation says that the field Rune sent its
  instructions in, `AGENTS.md` included, is never cached and is paid in full on every
  request. They are now the first message of the conversation there, which the
  documentation names as the way to have them cached, with an API key and on a ChatGPT
  plan. Older models and other services with the same API get what they got before.
- A session that was opened again started its spending limit from nothing and forgot the one
  `/budget` had set, so three visits could spend it three times. It goes on with the limit
  and with what it has cost, in the terminal and in editors, and `/cost` shows the same
  amounts as before you left.
- A spending limit given for an editor, with `--limit session_spend_cents=...` or as a
  variable, held for nothing in a session where `/budget` had been used. It comes first
  now, as in the terminal, and the error names what raises the limit that was reached.
- `rune ask --continue` and `--resume` said that the session goes on with the limit
  `/budget` gave it, and spent past it. Such a run now stops at the limit with exit code 3,
  and sends nothing when the session has reached it already.
- In an editor, and with `fork()` in Python and Node, a copy of a session started its
  spending limit from nothing. What was spent before the copy counts, as after `/fork`.
- A spending limit does nothing while no price is known for the model. Rune now says so when
  you set one, when a session or `rune ask` starts with such a model and when you choose one.
- An amount is written the same way everywhere, `$0.17`, with more digits only below a cent.
  There were four ways, one of them without the dollar sign.

#### What Rune says

- `/help` said that Shift-Tab can have you asked before each change. It is before each
  command: no mode asks before an edit in the project, and the reference now has the rules
  that do.
- A change that `/undo` took back looked as if it still stood when the session was opened
  again. A line says where the files went back, and forward again.
- `/mcp` said that no servers are configured where a project brings some that wait for your
  approval. It lists them, and the start of a session names them.
- A turn that goes on because no check has passed says who asked whom: "no full check has
  passed since the change; Rune asked the model for one". A failed check is no longer said
  to have come after the last change where notes changed since.
- The list of providers named its keys twice, and differently. At 50 columns a row that is
  cut now ends with a mark.
- `/compact` counted messages as turns and named a command that did not fit the line. It says
  that the earlier messages are a summary now and which key shows them.
- The status row of a summarized session that was opened again showed the size from before.
- `rune --resume` without an id lets you choose, as `rune -r` does; it opened the latest
  session, which is `rune -c`. `rune help` lists the three.

#### Installing and reading about it

- The Windows installer, piped into `iex`, left `$ErrorActionPreference` at `Stop` in the
  window it ran in, where the next error then ended the whole line.
- The reference says at its beginning where instruction files, long conversations, goals,
  models for smaller work and screen readers are described, and begins each section with the
  usual case. The troubleshooting page answers what people come with, and links inside a
  sentence work on the site. `examples/first-fix` has the commands for PowerShell.

#### The screen

- `?` lists every key in the viewer, one to a row and those you need first at the top. It
  was cut at every size, and showed a few letters of its second column at 80.
- The line that teaches the keys was grey and dim at once, about 2:1. It is grey.
- A pasted log came back as 300 lines when it was sent. A message of more than 24 lines is
  shown by its first and last lines, and Ctrl-O shows it whole. What is typed behind a
  pasted block is a line of its own, for the model as well.
- When the first message does not fit, Rune says that the window of the model is too small
  for its own instructions, and no longer to shorten a conversation of one word.
- What helps after an error is wrapped at words.
- The row of a command that goes on says `running in the background`. It named the command's
  session in full and was cut twice.
- Enter within a moment of a paste, where the console gives a paste as keys, became a line
  of it without a word. Rune says that another Enter sends.

#### Connecting a server of your own

- An address without a path, `http://host:8080`, ended in a bare 404. Rune asks at `/v1` as
  well and takes the address that answers.
- A server that needs no key can be connected: Enter alone, where the key is asked for.
- The row for any other service is called `your own server` and is the first behind `more`.
- The name of a provider, typed where the list is open, marks its row. It was kept as a
  message and sent to the model later.
- `rune connect` numbers its list from 1 to 7.

#### Secrets and private files

- A `deny` rule for a file and every tool (`tool = "*"`, `match = ".env"`) kept `read_file`
  from it, but not `grep_files`, `git_diff` and `cat .env`. It holds for all of them, and a
  search says how many files it left out.
- A call that names one of your private files is no longer cleared by the safety reviewer
  alone. You are asked.
- Passwords of four to seven characters in a `.env` file are hidden from the model too, and
  so are such passwords in an address there.
- A key pasted at the prompt before a provider was connected went out as the first message
  when it had no shape Rune knows, as those of Mistral and Z.ai. It is taken for a key, and
  one that several providers could have given is used for the one you choose.
- A command that still ran when you left, such as a server, was stopped without a word, and
  the next day the model believed that it was running. It is named when you leave, and both
  of you are told when the session is opened again. `rune ask --resume` tells the model too.
- `rune ask` names on standard error what it was not allowed to do, in a pipe as well.
- The row of a subagent shows what it was asked to do, and not a sentence for the model.
- `rune permissions` lists the mode and your own rules. It printed over a thousand built-in
  ones, which `--all` still does.
- In a subfolder of a project `rune -c` and `rune sessions` say that the folder above has
  sessions, and a session says which settings of the project are not read there.

#### Sessions and undo

- One message that was too long for the model, such as a pasted log, ended the conversation:
  every later message was refused as well, in a copy, after opening the session again and
  in the Rust SDK too. It is now left out, which the refusal says, and the conversation
  goes on. A saved session that got stuck this way goes on again.
- A saved session goes on with the model, provider, effort and permission mode it was left
  on, in the terminal, in `rune ask --continue` and in editors, and one line says so. It
  took them from the settings: a session left in `ask` or in plan mode could change files,
  and one on a cheaper model went on at the price of another. Full access has to be given
  again, and a flag comes before all of it.
- A whole-file write no longer replaces what you saved while the model worked. It is refused
  once, with the lines the model has not seen, and so is one over a file of which it read
  only a part. When a file tool does replace your version, Rune keeps it first and prints
  how to get it back. After an earlier change in the same turn nothing had it.
- A session with one damaged line in its log is listed as `damaged`, with the command that
  helps. It was in no list, and `rune -c` said there was no session. `rune session recover`
  keeps what follows the bad line too; it dropped all of it.
- A turn ends when its conversation can no longer be saved, in the terminal and in editors. It
  went on changing files that no log and no undo knew of, and a log that failed only for a
  moment had a gap nobody could see.
- An answer with two calls under one identifier no longer ends the session for good. Some local
  servers and gateways send them. A session it happened to can be gone on with again.
- On Windows files with a path of more than 259 characters are in checkpoints, and `/undo`
  brings them back. They were left out without a word.
- `/undo` says so when what a turn changed has no checkpoint: Rune was ended before the first
  one was ready, or the run took none. It said that no turn had changed files.
- A `/undo` that is cut off can be taken forward whole with `/redo`, and one that is cut off in
  `/rewind <n> both` leaves you in the conversation that knows of the files.
- What a long turn spends is in `rune usage` while it runs, not only once it has ended.
- A clock that was wrong once no longer empties the usage ledger, makes `rune -c` go on with
  the session of that day, or deletes the newest backup of the settings. A line of the ledger
  that cannot be read is left out of the report, which says so, and does not end the recording.
- A web page in place of an answer, as a hotel network sends it, is named at once with its
  title. It was asked for ten times and then called an incomplete stream.
- A `.rune-stage-` file that stayed in the project when Rune was killed while it wrote is
  removed when the session goes on.
- `rune -c` goes on with a recovered session, whatever the damaged one did last.
- Permission rules read a command line as the shell does in more places. A refusal that names
  a whole command holds with a blank before it, behind `coproc`, and after `&>` where the shell
  is not bash. Leave for one command, `cat notes`, no longer covers `cat notes > ~/.bashrc`, nor
  one that ends in a backslash, a carriage return or a space that does not break. A test holds
  thousands of random lines against real shells.
- `/undo` asks before it takes away a folder you made where a file of the session was, or a
  file where a folder was. It deleted them, and with an ignored file among them it stopped
  half way and `/redo` had nothing.
- A file that cannot be put back, for one because another program has it open, is named, and
  no other file is changed either. The undo stopped in the middle, without a name.
- After a crash the second `/undo` no longer brings the work of the later turn back, and
  `/redo` brings back a turn that was cut off, as was promised.
- What you add to a file after the model changed it, while the turn still runs, is asked about
  before `/undo` takes it away.
- A file the model reached through a link, a short name or another spelling of the project's
  path goes back with the others. It was left as it was, without a word.
- Without a git repository `/undo` asks in a session opened again, too, before it replaces or
  removes what you wrote since, and so it does with a renamed file. Both were gone for good.
  What went back once does not go back again after a restart, and a rename can be undone after
  one.
- A permission mode belongs to a session only if it was chosen for it, by a flag, a variable or
  `/permissions`. A `permission_mode = "ask"` set later holds for older sessions as well, and in
  editors a stricter mode given for a run is not loosened by the session. `/permissions` and
  `/plan` are kept at once and not with the next message.
- A recovered session goes on in `ask`, and `/undo` in it takes back only what it changes from
  then on: the lost line may have said something of either. A session that lost the line with
  its folder is listed, and recovered into the folder you are in.
- On Windows with Git's shell every line of a command without a blank runs. Only the first did,
  and the command counted as done.
- A file in UTF-16 that the model has read whole counts as read, and can be written.
- `rune session restore --checkpoint` names the files that are not as in the checkpoint.
- Several `/undo` in a row, `/rewind` and `rune session restore` leave your own files alone.
  The second `/undo` deleted files you had made between two turns, without asking, and
  `rune session restore` did so with exit code 0. A file only you touched stays, and one you
  changed after a turn had is named first and needs `confirm` or `--force`.
- The first turn in a very large project can be undone although it was over before the
  project was saved, as long as only file tools changed something.
- Without a git repository `/undo` goes back to what you saved between two changes of the
  session, and with another `/undo` to before the session. It went past your version.
- What you tell Rune while it works stays in the conversation, where the model got it. It
  stood above the prompt until then and was nowhere afterwards, so it looked ignored. The
  transcript under Ctrl-O shows your words without the marks the model gets with them.
- A session opened again says what you denied: `denied: npm install left-pad (use no
  packages)`. It said `denied` alone, since the question before it is not shown again.
  Sessions saved by earlier versions show it too.
- `/diff` names the key that leaves it first. At 80 columns the row under the changes ended
  before it, and nothing said how to leave until there was a comment. The viewer of Ctrl-O
  does the same.
- `@` finds a file that a turn, an undo or you made a moment ago. The list was up to 30
  seconds old, and a new file did not match. It is read again in the background after a
  change and when nothing matches, and typing does not wait for it.
- A session with a recent Claude model goes on after its instructions or tools changed, by
  `/reload` or a server that connected late. These models take their own reasoning back only
  behind the text it was written for, and every message after such a change ended with
  HTTP 400. The request is now sent once more without the old reasoning.
- `rune sessions --limit` gives up to 100 sessions and its pages lead to the oldest. Both
  ended at the 50 used last.
- `/diff` shows what commands changed too, and still knows a session's changes after you
  come back to it. It listed only the files the file tools had changed in this run. Without
  checkpoints that is still so, and it says it.
- `rune sessions prune` removed old sessions only among the 50 used last, and `rune session
  delete` did not find any other. Both see every session now.
- `rune tree` and `/tree` crashed on a session of some thousand messages. The rows of a
  conversation also moved two columns to the right with every message; they stand under
  each other now, and only a second answer to the same message is one step in.
- `rune -c` opened the newest session even when nothing was said in it, so looking in and
  leaving hid the work of the day before. Such a session is skipped there, by `last`, in
  the list of `/resume` and in `rune sessions`.
- A session opened again showed Rune's own notes as your words, and calls as raw
  arguments. It is drawn with the rows of a running session now, with coloured changes
  and the notes as short notices. `/export html`, the list of `/rewind` and an editor
  that loads the session tell the notes from your words too.
- Leaving a session that had a turn says `saved; rune -c goes on here`, and `rune -c` in a
  folder without a session says so and opens a new one instead of failing.
- A long request survives a compaction. Of a pasted specification only the first 2,000
  characters were kept word for word; the first and the newest message are now kept whole,
  in up to 16 KiB for all of your messages, and one that does not fit is stored where the
  model can read the rest.
- A session opened again knows its plan, the files it changed and read and its last checks.
  A later compaction told the model about none of the work done before the break.
- `/undo` deleted a file over 2 MiB that git does not track when the turn had made it
  smaller than that. No checkpoint held it, so nothing brought it back. It stays now.
- A conversation started with `/new` had no title. It takes one from its first message.
- `/undo` deleted ignored files, such as a local database or `.env`, after a turn that
  had changed `.gitignore`. They stay, and the list says so.
- Undo gave a file only you could read to everyone on the machine, and took a group's
  right to write away. A file comes back with the permissions it had.
- After `/new`, `/resume` or a rewind, `/undo` could take back what the conversation
  before it had changed as well. Each conversation now undoes its own turns only, in a
  folder without a git repository too.
- A conversation opened again, or taken back with `/rewind`, sent the hidden reasoning of
  one provider to the next one you chose, which refused every message. Reasoning now goes
  back to the provider that wrote it and to no other, also from sessions of earlier versions.
- A conversation started with `/new` opened with the instructions of the one before: an
  older `AGENTS.md`, a goal that was no longer set, and without the agent profile in use.
  It now opens with everything as it is, and with the same bytes when nothing changed, so
  the provider's cache still applies. A failed message is no longer sent into it by Enter,
  and a session opened with `/resume` keeps its own goal and instructions.
- After a crash while a command ran, `/fork` and `/rewind` failed for the rest of that
  session, and `/rewind` with files had already put the files back. Both work, and files
  only go back when the conversation can.
- A message queued while the provider declined a request was sent to the same model as soon
  as the model list closed. It waits in the draft, as after any other failed turn.
  before it had changed as well. Each conversation now undoes its own turns only.
- `/undo`, `/redo`, `/rewind` and `rune session restore` give a file back byte for byte.
  Where `.gitattributes` tells git to convert it, a file could come back with other line
  endings or in UTF-8 instead of UTF-16. For the same reason `auto` mode refused to remove
  such files, and now it can.
- One file or folder git cannot take in no longer ends undo for the whole session: a
  repository without a commit inside the project, or on Windows a file another program
  holds. A checkpoint leaves it out, and undo leaves it as it is.
- With `--accessible` a line typed before an approval or a question is shown no longer
  answers it. A `yes` typed ahead ran the command, and any other prompt denied it and was
  lost. The line stays the next prompt; in a script, answer once the question is printed.
- A turn of `--accessible` no longer keeps a processor busy once its input has ended.
- An image in a message sent while a turn runs reaches the model. Only its label was
  sent, without a word. Such a message waits for its own turn, after Enter too.
- `/redo confirm` brings a turn back although files changed outside the session since.
  `/redo` advised `/undo confirm` there, which took back another turn instead.
- `rune sessions stop` right after `rune ask --background` stops the run. The request was
  dropped while the run still prepared its turn, and it went on.
- `/compact` can be stopped, with the keys that stop a turn or with `/cancel`, and it is not
  sent once the spending limit is reached.
- A first checkpoint that took over 30 seconds failed and left a lock behind that made
  every later one fail, so nothing could be undone in that project.
- `/undo`, `/redo` and `/rewind` put many files back at once. On Windows it took over 10 s
  for 150 files, since git was started twice for each.
- A conversation with a model whose context window nothing states was never
  compacted, though the documentation promised 128,000 tokens. A server that
  silently drops the start of a long prompt then lost it unnoticed. The
  documented default now applies in every host, and a reported token count too
  small to be the request's size no longer hides how large it is.
- A subagent summarizes earlier work when its conversation nears its model's window. It
  used to fail there, and everything it had read was lost. One that stops early for
  any other reason now returns what it said and which files it had looked at. It follows
  the instruction files of the folders it works in, sees images it reads, reads several
  files at once, and waits for a slow or failing provider as long as the run that started it.
- Pruning and compaction could edit earlier turns that carry signed reasoning
  (Anthropic, Gemini and Responses) in terminal sessions and in `ask` runs with
  `--image`, which those providers reject: the provider wrappers that add image
  bytes did not pass on whether a turn's reasoning is signed.
- `rune ask` kept the instruction files it started with after compacting the
  conversation, even when they had changed since: the lines saying they changed
  went with the summarized turns, so the model went on with the old rules. A
  compaction now reads them again, as an interactive session already did.
- Claude Sonnet 5.6 refused requests that ask for as little reasoning as
  possible: `--effort none`, and the summary that recovers a conversation which
  outgrew the context window.
- A call you interrupt tells the model that you stopped it and what it had printed
  by then. It was told only that the call was cancelled.
- The undo preview says what undoing does to each file. It marked a file it would
  delete with `A`, for added.
- Two quick presses of Escape are two presses again when a slow link or a busy machine
  delivers them together, so rewinding and interrupting no longer need another try.
- A second session opened in the same folder took the unsent draft of the first one. Each
  keeps its own now, and a draft that comes back after a crash has the text that was
  pasted into it, where only its label came back.
- A prompt that was the last one in another folder, such as "continue", is recalled in this
  one too.
- Two sessions open at once overwrote each other's prompt history.
- Streamed text could be drawn twice within one 16 ms frame when two threads
  asked for the frame at once.
- `/export` and `/copy all` hold the whole conversation after a compaction. Everything before
  it was missing, and the summary and notes of Rune stood under `You`, as if you had written
  them.
- After `/rewind` or `/fork`, and in a session made with `rune session fork`, the model can
  still read the rest of a long output. It was told that there is none and ran the command
  again.
- `rune sessions prune` goes on when one session cannot be removed, for example because
  another program has a file of it open. It names that one and ends with status 1.

#### Connecting

- An answer without a word showed nothing but the token count. The terminal and `rune ask` say
  `the model answered nothing` and what to do next.
- After an HTTP error of 500 and above Rune said that the provider had rejected the request.
  It says that the provider has a problem of its own.
- With `RUNE_PROVIDER` and a key but no model, the first word you typed became the model when
  the provider's list could not be read. Rune starts on the default model of that provider,
  in `rune ask` and editors too, as it did with `--provider`. In the model list, a name
  nobody listed is asked about once before it is used.
- A key the provider refused was saved, and `rune connect` said "connected". For a service
  without a default model it asked for a model next, so the right key, typed then, became
  the name of the model and was written to `config.toml`. Rune now asks for the key again in
  a terminal, exits 1 elsewhere, and saves nothing.
- A wrong key in a variable could not be replaced: every hint named a command that used the
  variable again. `/connect NAME` and `rune connect NAME` now ask for another key at once,
  and that one is used for the provider from then on, though the variable is still set.
- `OPENAI_API_KEY` was sent to any address you typed. Rune asks first, once per host, and a
  script says yes with `--key-env OPENAI_API_KEY`. A gateway that is configured already keeps
  working without a question.
- An API key pasted into the prompt before a provider was connected was shown, saved as a
  draft and sent as the first message. It is taken out, and Enter connects the provider it
  belongs to when there is only one.
- Without a network the session said `provider error` for a while and then `io: No such host
  is known. (os error 11001)`. From the first retry on it now says `cannot reach
  api.example.com`, in `rune ask` and editors too. A host name that is not found counts as a
  lost network and is tried for up to 2 minutes in a run and 10 in a session. A model server
  that is off is named the same way: `nothing is listening at 127.0.0.1:11434`.
- An error inside a session no longer names `rune connect`, `rune models` or `--model`, only
  commands that work there.
- An unknown command names the one that was meant: `/undoo` names `/undo`, and `/clear`,
  `/config`, `/usage`, `/review` and others say what does it here.
- The list of providers no longer says that Ollama is running when it is not, and a server
  on this machine can be given as `localhost:11434`.
- The safety reviewer of `auto` mode and the image model were asked in the plain request
  format, whatever the endpoint takes and whatever `[providers.<name>.compat]` says. At an
  endpoint that refuses it no command could be reviewed, so all of them were held.
- `rune auth` lists every connection, not only the one in use, and `rune auth logout NAME`
  removes the key of any of them. `--json` has the others in `also_connected`.
- `rune --provider openai ask "..."` without a model named said that none is selected. It
  takes the model used there last, or the provider's default.
- With a valid Anthropic key, `rune connect anthropic` ended without a model,
  pointed at `rune models`, which failed, and `rune` then opened an empty model
  list.
- `rune connect` and `rune workspace add` rewrote `config.toml`, dropping its
  comments and changing its order. They now change only the lines they have to.
- `--provider` with the name of a provider connected at an address of its own goes to
  that address with its key. It used to know only the providers Rune ships with.
- After a session moved to another provider, `review_model`, `compaction_model` and
  `vision_model` still named models of the one it left, and each request to them failed.
  One the new provider is not known to serve is set aside, and Rune says so. `rune ask`
  does the same with one left over from an earlier provider.
- A session started with `--offline`, `--network` or a limit on the command line lost
  it when the first start connected a provider.
- `/connect` in an `--accessible` session read its answers from the same input as the
  session and could lose the first one.

#### Settings and flags that had no effect

- `exit`, `quit` and `:q`, alone at the prompt of a session, went to the model as a message
  you paid for. They leave the session. So did the name of a setting with a slash, such as
  `/plan_model`: you are told how to set it, and nothing is sent.
- Words a command does not take are refused: `rune limits set` and `rune sessions frob` ran
  without them. So are `rune sessions --limit` outside 1 to 100, which was cut, and
  `rune config set theme` with a theme that does not exist.
- A user setting in a project's `.rune.toml`, such as `allow_unsandboxed` or `web_tools`, is
  reported as one. Some were called unknown keys.
- `auto_upgrade = "off"` keeps `rune doctor` from asking for the latest release.
- `rune permissions --explain skill:NAME` and `subagent:run` say that `auto` mode runs them,
  as it does.
- `context = false` had no effect: `AGENTS.md` and the other instruction files were
  sent anyway. It now keeps them out of `ask`, the terminal and editor sessions.
- `--no-additional-dirs` worked only for `rune sandbox`. It applies everywhere.
- `--provider`, `--theme` and `--add-dir` accepted names that do not exist. They
  are refused, with the closest provider or the list of themes. A theme name in
  `config.toml` that does not exist is said at the start of a session.
- `session_titles = false` still named sessions.
- `provider_order` had no effect on Vercel AI Gateway, which reads it elsewhere.
- `rune prompt --show` prints the list of skills at the length a session sends it when you
  declared the model's `context_window`.
- `rune review` told the model about your skills and refused each time it loaded one.
- `rune bench` dropped `--agent`, `--network`, `--fast`, `--trace` and other global options
  without a word. Its runs get all of them; the permission mode stays full access.
- Skills in a project's `.rune/skills` folder are found. Its commands and agents
  already were.
- The list of skills the model is given follows the `context_window` you declare in
  `rune ask`, `rune review` and editor sessions too, not only in the terminal: longer for a
  large window, shorter for a small one.
- `rune ask`, `rune review` and `rune bench` say when `allow` rules of the project wait for
  your approval, and where to review them.

#### Scripts and checks

- `rune usage export --by day` ignored `--by` and is refused now, since an export is not split.
- `rune resume` and `rune ask --resume` with a name that no session has said only how many
  characters were expected. They say that there is no such session and name `rune sessions`.
- `rune ask` at a terminal showed nothing until its answer. Each tool call now has one line on
  standard error when it ends: the tool, what it was about and how it went. Pipes, `--json`,
  `--jsonl` and standard output are as they were.
- `rune ask` run by a program that leaves standard input open no longer says that nothing
  arrived on it. It speaks up only when input comes too late to go with the prompt.
- `rune ask --goal ... --judge` exits 5 when the run ends without reaching the goal, with
  the reason on standard error and `goal` in the JSON result: `not_met`, `blocked` or
  `unknown`. It exited 0 whatever the judge said, and a judge that answered in prose counted
  as success; it is asked once more now.
- `cat log | rune ask "explain this"` dropped what was piped in. It is now sent
  with the prompt.
- Files changed by a command, and not by an edit tool, count as changes. A run that
  edited through the shell reported `not_applicable` and was asked neither to check
  its work nor about tests it had changed.
- `changed_files` leaves out build output in a repository without a rule for it. A
  Rust build was reported as 161 changed files when two had been edited.
- After a run is asked to check its work, its answer keeps the explanation of the
  change and adds what the check showed. Only the last part was kept.
- `python -m unittest discover` with a file pattern that matches every test, such as
  `-p "*.py"`, counts as running the whole suite.
- `rune bench` fails a run that changed or removed a line of a protected test, or added or
  removed a file there, whatever `verify` says; it was marked `tampered` and still counted as
  passed. Lines only added to a test are allowed and marked `tests extended`, and caches that
  running the tests writes are no longer taken for changes.
- `rune ask` prints what helps after a run that failed part way, not only what failed.
- `rune review` finds what is staged in a repository without a commit, and new files outside
  the folder it is started in. A diff program or colours you set for git no longer get into
  the diff the model reads.
- A test command run again in another folder, such as another package of the same
  repository, is no longer compared with the run in the first one.

#### Local model servers

- Thinking that a local model wraps in `<think>` tags is shown as thinking. It used to
  open the answer, in `final_output` too.
- The context window a vLLM or llama.cpp server states in its model list is used
  by sessions that read the list. It was ignored.
- A model list that states both the window a model was loaded with and the longer one it was
  trained for, as a llama.cpp router did, is read for the one it was loaded with. A Text
  Generation Inference server on this machine or network is asked for its limit.
- A failed tool result carried a field, `is_error`, that is not part of the Chat
  Completions protocol and that strict servers refuse. The text now says the call
  failed. A server that reads the field gets it with `tool_result_is_error = true`
  under `[providers.<name>.compat]`.
- A stream with `"audio": null` in it ended the turn.

#### MCP servers, web search and hooks

- A server that wants a token can be configured: `rune mcp add NAME URL --header
  'Authorization: Bearer ${TOKEN}'` said "added" and the server then never started. It works
  in the user configuration and, once the project is approved, in `.mcp.json`. The value is
  read when the server starts and shown nowhere. A token written out is refused at once.
- A declaration of a server that is refused says what is wrong with it.
- An MCP tool that reports an error is shown to the model as failed whatever the
  provider, and an image it returns is sent to a model that can see it, one for each
  result. Images, resources and structured results used to vanish without a word; what
  is left out is now named. Editor sessions mark an MCP server's text as untrusted, as
  other sessions already did.
- An MCP server that prints an ordinary line on its standard output no longer loses
  its connection. The line is skipped, and `/mcp` and `rune mcp check` say so.
- An MCP server that sends ids back as text works. It seemed to have no tools.
- An MCP server that answers a call with broken JSON fails that call after two seconds, and
  the call says so. It was waited for a whole minute, and then ended.
- When the search page refuses Rune, `web_search` says so and what to do about it.
  It reported "no results", for any query. After a refusal the tool is not offered to
  the model in sessions started within a day, unless there is a key.
- Hooks saw `max_tokens`, `input_tokens` and other counts as `[redacted]`.
- Stopping two calls to an MCP server in a row no longer removes its tools from the session.
- `rune mcp login` refuses an answer that comes from another authorization server than the one
  that was asked, and registers Rune as a program on your machine, not as the website that a
  server may assume otherwise.
- A call to an MCP server that takes long no longer holds up calls to other servers, `/mcp`
  and the requests of subagents.
- A local MCP server is told that a call was cancelled before it is ended, and every server
  is told when a call is given up because it took too long.
- Escape and Ctrl-C stop a call to an MCP server over HTTP. The turn waited for the answer,
  up to a minute.

#### Editor sessions

- Errors such as "must contain some text", which an editor shows alone, name the field.
- A conversation opened again in an editor shows what its edits and writes changed, the
  reasoning of the model and the plan as it was left. They were gone.
- A call that was running when the user stopped the turn stayed "in progress" for a program
  that does not close such calls itself. It is told as failed before the turn is answered.
  A stopped or failed turn told the size of the context twice.
- The editor's context meter fell to nothing after each answer of a server that sends no
  token counts, however long the conversation was. It keeps what it showed.
- `session/list` without a folder listed the sessions of the folder `rune acp` was started
  in, often none. It lists those of all folders, each with its own, in pages when there
  are more than `list_entries`. A `cursor` Rune did not give is refused.
- An editor that chose a model of a provider or account which is not connected any more was
  told yes, and the request went to the provider in use, with its key, for a model that is
  not there. It is refused now and says which one is not connected.
- `session/resume` and a fork offer `/undo`, `/redo` and the custom commands, and say what
  `session/load` says: that the session went on at another provider because its own is not
  connected, or that full access has to be given again.
- A call that plan mode or a `deny` rule refused reached the editor as the failure of a call
  it had never heard of, which Zed shows as "Tool call not found". The call is told first.
- A request that Rune could not read was answered without its id, so the client waited for
  ever: a photo of more than about 6 MB, a text cut in the middle of an emoji, a frame
  without its version. Each is answered under its own id now, and half an emoji becomes
  the replacement character. A tool of the client whose answer is too large fails at once
  instead of after 300 seconds.
- While one session opened, no other of the same connection heard a stop, an answer to a
  permission or a prompt: for half a minute when an MCP server did not answer, and up to
  two seconds when another process had the session open. Opening, closing and deleting no
  longer hold up anything but the session they are for.
- An editor that opened a conversation which was deleted, or is on another computer, got an
  empty one and heard nothing. It worked in the folder `rune acp` was started in, not in
  the project. `session/load` and `session/resume` now answer with the error -32002 and a
  sentence for the user, and nothing is made. The other requests that name a session which
  is not there have that code too, in place of -32602.
- A conversation whose project was moved or renamed worked on in the old place, which it
  made again. It now works in the folder the editor names, is listed there, and says so,
  also when both folders exist. `/undo` takes back what was done there.
- A `cwd` that does not exist, or is a file, is refused. The session opened, and the
  first file written made the folder.
- An editor opened and closed without a word leaves no untitled session in its list any more.
- After connecting a provider in the terminal an editor opens, the thread goes on. The
  connection the editor kept went on refusing every session until the editor was restarted.
- What Rune has to say beside the answer, such as project rules that are not approved,
  reaches an application that knows notices as a notice. As a message it became part of the
  titles and commit messages an application lets the agent write.
- An editor is told the title of a session with its first prompt.
- An application that knows a later version of the Agent Client Protocol can open a
  session. Rune answered with the version it speaks, as the protocol says, and then
  refused every session. T3 Code asks this way.
- Zed shows the mode of a session again: `ask`, `auto`, `full_access` and `plan` are one of
  the session's options too, because a client that shows options leaves out the list of
  modes. A file or folder mentioned in a prompt no longer fails it, and a prompt with a
  mention is not shown twice.
- An edit, write or patch shows its change in the conversation of an editor or application,
  whether it was asked about or not. Every tool call names the files it is about, patches
  and moves are marked as changes, and a permission request carries the whole command or
  the arguments. After reopening a session, a tool call is titled with its file or command,
  not with the tool's name.
- MCP servers of an editor session run in the project it has open, and are told of it.
  They ran where the editor had started Rune, so `./tools/server.js` was not found or a
  file server showed another folder.
- Editor sessions (`rune acp`, `rune rpc` and the libraries that start them)
  could not run any shell command on Windows: an approved command was still
  refused because Windows has no command sandbox. They now follow
  `allow_unsandboxed` as the terminal and `rune ask` do.
- Editor sessions ignored permission rules. The shipped rules, your
  `[[permission.rules]]` and the project's now apply, so reads and safe commands
  no longer ask and a `deny` holds. The rules follow the mode the client picks.
- An editor session that was closed and opened again had lost every tool call
  and result, and kept only the prompts and final answers. Each response, result
  and correction is now saved as it happens, so a reopened session continues the
  same conversation, even after the server was killed during a command. Sessions
  saved before this change stay as they were written.
- Editor sessions sent every provider the same plain request. Choosing a
  reasoning level with a current Claude model failed, DeepSeek and Kimi did not
  get their reasoning back, and provider routing, fast mode, temperature and the
  model's real context window were ignored. Requests now have the shape
  `rune ask` gives them.
- An editor session has what a terminal has in the same folder:
    - the settings, permission rules and command tools of its own folder. It used those of
      the folder the editor had started Rune in;
    - MCP servers you configured, and approved project servers, beside those the editor
      brings. For the same name the editor's is used;
    - hooks, project hooks once they are approved. A `pre_tool` hook that guards the
      terminal was silently absent in an editor;
    - `auto` mode: what undo can take back runs, the safety reviewer judges the rest, and
      only what neither settles is put to you, with the reason. It used to put every open
      call to you;
    - `/undo` and `/redo`, which put the project's files back, turns of an earlier run
      included. They are offered where the folder has a repository;
    - the `AGENTS.md` files of the folders it works in. An edit to an instruction file
      reaches the model as a note instead of rewriting the start of the conversation, which
      cost the provider's cache;
    - the skills it is told about, and subagents.
- Two sessions of one editor work at the same time. The second waited for the first's
  turn to end, an open approval included.
- `rune sessions` and `rune resume` find editor sessions on Windows, and an editor lists
  the sessions of the terminal and `rune ask` for the folder it names. An editor session
  is named after its first prompt instead of `untitled`.
- `rune acp --agent NAME` starts an editor's sessions with an agent profile. The flag
  was accepted and ignored.
- In an editor session an image a tool reads or an MCP server returns is shown to a model
  that can see it, and a fetch from your own network can be approved.
- An editor shows what the terminal shows as a notice, such as a retry of a failed
  request, apart from the answer.
- In an editor session, a permission request named a tool call that did not
  exist. It now carries the identifier of the call it is about.
- In an editor session, an image prompt that also used plan mode or a custom
  command lost the plan mode note or the command's expansion for that turn.
- An answer that goes on after Rune asked for a check starts a new paragraph in an
  editor. The two parts ran together.
- An editor that changed to a model of another provider right after an answer could be
  told that a turn was still running.
- The mode chosen in an editor holds from the next call of the turn that runs, and of its
  subagents. A turn in `full_access` went on without asking after a switch to `ask`.
- An editor session opened again under another name of its folder, such as a link or the
  short form of a long name on Windows, sent a changed opening, which cost the provider's
  cache of the whole conversation.
- An editor session keeps the published prices and context windows fresh, as the other
  ways of running Rune do. Used only from an editor, Rune never fetched them.
- A setting that the model's provider cannot take is refused when a session opens in the
  folder that has it, instead of failing at the first request.
- A prompt that waited behind a running turn was still sent, and its commands run, after the
  client had deleted the session or left. It is answered as `cancelled` without having run.
- A signal that came while Rune waited for the next message could end the connection to an
  editor, an MCP server or a plugin. The read is repeated.

#### Windows

- A light terminal gets the light colours. Rune did not ask for the background on Windows
  and took every terminal for a dark one, so the changed lines of an edit could not be read
  on white. Windows Terminal answers since version 1.22. Where a console does not answer,
  text keeps the terminal's own colour, and `/theme dark` brings the dark colours back.
- A paste of 200 lines took 22 seconds and more, during which the lines ran over the screen,
  and could end up in several pieces. It takes about two now and is one. The path of an
  image that is pasted or dropped becomes an attachment, as on other systems.
- A paste whose lines end with a line feed, as some terminals send it, was sent line by
  line, each as a message. It is one paste now, and Ctrl-J makes a line break where it sent
  the message. So does Ctrl-Enter, which the console does not tell from it.
- The list of keys that `?` opens stays until a key is pressed. It closed when the `?` key
  was let go.
- Characters that need AltGr can be typed: `@`, `{`, `[`, `\`, `|`, `~` and the euro sign on
  German, French, Spanish and similar keyboards, and the Polish letters. Nothing appeared.
- An MCP server, a hook or a project tool named by a script, such as `npx`, starts. It said
  "program not found", although the same name worked in every shell.
- Ctrl-G opens the draft in your editor and `v` in the transcript opens the pager. Both were
  given a file name with quotes in it. Without `EDITOR` the editor is Notepad.
- `rune upgrade` and `auto_upgrade = "install"` failed with "Access is denied" on the
  installed program, since Windows does not let a running one be replaced. It is now moved
  aside, comes back if the new one cannot take its place, and is deleted when Rune next
  starts. `rune uninstall` works the same way, and names the file that is left.
- `rune sandbox explain` said that Windows has no supported sandbox, a line above the one
  that says how to choose it.
- `rune permissions --explain` and `rune mcp check --json` show Windows paths without the
  `\\?\` prefix, and the hint for a session of another folder names no `&&`, which Windows
  PowerShell does not have.
- A test file that the model names with backslashes, such as `tests\parser.rs`, counts as
  one in the result of a turn and in the notice about rewritten tests.
- The Windows install script adds its directory to the user's `PATH` and to
  the PowerShell session that ran it, so `rune` works straight away; it used to
  print a command for you to run. `RUNE_NO_MODIFY_PATH=1` keeps the old
  behaviour.
- On Windows, Python run by a command no longer stops when it prints text outside the
  machine's code page.
- The first search of a large project on Windows was slow, because `grep_files`
  opened one file at a time while the virus scanner read each. It now reads up to
  16 at once, fewer on a machine with fewer processors. Results, their order
  and their pages are the same.
- On Windows `rune mcp login` opened the browser on a login address that was cut off at
  its first `&`, so the login page refused it.
- On Windows the file tools refuse a name the system takes for something else, such as
  `nul`, `com1.txt`, `a:b` or one that ends in a dot, and say why.
- On Windows, closing an MCP server took about two seconds.
- `rune workspace add` writes and shows a Windows path without its `\\?\` prefix.
- When a command leaves processes running, such as `npm run dev &`, its result says that they
  were ended with it and how to keep one. The model was told only that the command went well.

#### Linux and macOS

- Closing the terminal, or ending Rune or an editor's server with a signal, ends the commands
  it started. On macOS, and on Linux without a sandbox, a development server kept running and
  held its port.
- On Linux and macOS, Rune would not start when its configuration folder had been
  made by hand with the usual permissions. That folder is now closed to others
  instead, unless others could write to it. Folders that hold credentials are
  still refused when they are open to anyone else.
- The state folder is private whoever makes it first. It could be left open to others, and
  what came next was refused for it. The very first session refused to start when an MCP
  server was configured, since its cached tools were saved first, `rune ask --no-save` as the very first command had
  the next saved run refused, and of two sessions started at the same moment in a new home
  one could be refused.

#### Libraries

- Python and Node: an `approve` that raises ends the prompt with that error. The model was
  told that nobody had answered, and the program never heard of its mistake.
- Failures of the Python and Node packages name their cause: a program that cannot be
  started and a `cwd` that is no folder were both "file not found", and a `rune` that was
  ended seemed to have ended because a client had opened a connection.
- The result of a prompt in Python and Node has the tokens of the turn (`usage`) and whether
  what it changed was checked (`verification`). Rune told them and the packages left them out.
- Rust SDK: `Agent::close` returned the failure of the last turn, though the agent was
  closed. The turn's own result tells it.
- Rust SDK: `Turn::canceller()` stops a turn from another thread, as a stop button does.
  Only closing the agent did that, which ended its conversation.
- A tool of a program is told that the user stopped the turn, with `$/cancel_request` over
  the protocol, `cancel_event()` in Python and a `signal` in Node. It worked on for as
  long as it took. An open question and an approval are withdrawn the same way.
- A read-only tool of a program, over the protocol, in the Rust SDK or in the browser, was
  asked only every second time when the model called it again with the same arguments: the
  model was told that nothing had changed, which Rune cannot know. It is asked each time.
- Python, Node and the AI SDK adapter: what Rune itself has to say, such as that it tries a
  request again, is an event of its own (`notice`, in the adapter a `raw` part) and no
  longer mixed with the text or the reasoning of the model.
- Python and Node: a notice of Rune that came while no turn ran, such as one that names the
  project's MCP servers that were not started, reached nobody. The next turn begins with it.
- Node: a prompt sent after the `rune` process had ended never settled. It is rejected with
  what the process said.
- Python and Node: a prompt over 8 MiB never returned. It is refused at once. A tool that
  returned more than that, or in Python called `sys.exit()` or returned a file name that is
  not text, stalled the turn for 300 seconds; the model is told of the failure at once.
- `askStream` of the Node package failed on every run, since it did not know the newer
  records of `rune ask --jsonl`. It yields all of them, and what a later version adds.
- The C library sent the key in the wrong header for the `anthropic` and `gemini` dialects.
- In the browser package a conversation that outgrew the model's window failed on every
  later prompt. It is summarized and goes on, and requests are shaped for the model.
- In the Rust SDK `usage()` counts the summary requests of a compaction that failed.
- In a program that embeds Rune, a tool that panics is a failed result and the
  turn goes on.
- Python: leaving `session.stream()` before the end stops the turn. The next prompt returned
  the rest of the old answer, and the old turn was paid for to its end.
- Node: leaving `session.stream()` before the end stops the turn, where it waited until the
  turn had ended by itself.

#### Everything else

- Nothing is called verified any more that no test looked at: a script in a folder of tests
  counted as the test suite whatever it did, and so did a test runner asked for its version.
- A model that had changed a file and tested it in one command was often asked to test again,
  which cost two requests and never found anything. Whether something ran after the change is
  now told by when files changed and when the command printed, not by its words. Tests that
  passed after the last change count as such whatever the command does after them.
- The reports of `pytest -q` and of Python's own `unittest` are read, so a run shows how many
  tests passed and failed first.
- On Windows with Git's shell two backslashes in a command arrived as one. Files written by a
  command lost every second one, and a line that was judged as an `echo` could run another
  program, unasked in `auto` and past a rule that denies it. What runs is now what was judged,
  letter by letter.
- Tests that began in the background before an edit no longer verify it.
- A long conversation is summarized from the provider's cache with models that may answer at
  length, too. Old results were taken out just before, so the summary of 165,000 tokens was paid
  in full.
- A long message, such as a pasted log, ended the conversation when it took more than about two
  thirds of the model's window. Room is now kept for what an answer needs, not for the longest
  one the model can give, and a table of numbers is no longer taken for a third of its tokens.
  A message longer than the window is given in part, and the model can read the rest.
- A conversation no longer ends with "the retained conversation does not fit the context
  window" when what was just pasted, read and answered is more than the window holds. The
  longest texts are cut to a fair share and stored, and the model can read the rest.
- With a window of 8,000 to 10,000 tokens a summary was made of nearly nothing, or refused, and
  the session stopped. A quarter of the window is for the summary there, and the rest for what it
  is made from. Where a provider counts more than Rune, the summary is sized by its count.
- A message with a line such as `</message>` in it, as in pasted XML, lost what stood after that
  line at the second summary.
- A server that calls its stream of events a page is read all the same.
- The list of models offered the arrows for the effort of a model that takes none.
- A resumed session was paid for in full where Rune had repaired a tool call: the call came back
  as the model had written it, not as it had been sent. Claude models refused their own signed
  reasoning then, and it was dropped. In a conversation of ten messages this happened twice.
- A message sent when the conversation was just due to be summarized could go unanswered with
  Claude, GPT and Gemini models: it stood in the summary as history, and the model went on with
  the work before it. It is a message of its own now, and a model that was in the middle of its
  work is told so.
- In a long turn with Claude, GPT and Gemini models the second summary lost the request the
  model was working on, and whatever else you had sent in the turns before it that were kept as
  text. The model went on from its own notes and guessed the rest.
- A summary due when you send a long message no longer pays for that message as well.
- After a summary the model could have forgotten a rule of two lines, because a pasted file
  before or after it took the space for your own messages. Short ones are kept first, and each
  long one with its beginning, its end and the place of the rest.
- What was said before a long message is summarized from the provider's cache. Both together did
  not fit, so the whole conversation was paid for once more, at every step.
- Reading a data file whole put 20,000 tokens into the conversation, twice what a source file
  may take, and every later request carried them. A table is cut where its tokens reach the
  same limit, with the line to go on from.
- With a low output ceiling, models that think within a budget had one token left for the answer.
- A model that had only changed tests it had just written was told that it had changed existing
  ones, and one that had said which tests fail was told that a check failed. In seven real
  projects these two notes caused a fifth of the requests. A test counts as changed when it
  lacks a line it had before the turn.
- A provider that breaks off in the middle of an answer was often given up on, some with an
  empty line and nothing else. It is asked again, whatever a gateway calls the failure. An
  empty answer before any work is asked for again too, and then said.
- One tool of an MCP server with a parameter like `$filter`, or a schema of an earlier version,
  made Claude's API refuse every request of a session. Such a tool is found by search and
  called that way.
- A tool call whose input was a list or a text ended a session with a Claude model: every
  later request was refused.
- Two calls under one number, and a call without a name, as some servers send them, ended the
  turn. The first are told apart, the second is answered.
- On Windows with Git's shell, a command of more than about 8,000 characters ran only up to
  there and was reported as done, so a file written that way was cut off.
- A script of many lines was held up before it ran: 1,600 lines for a minute. It is judged
  at once.
- `./src/*.ts`, a list such as `*.ts,*.tsx`, a full path and a folder such as `src/` find
  files in `glob_files` and in the `include` of `grep_files`. They found nothing, as if the
  project had no such file. A search whose filter lets no file through says so.
- An edit whose old text matched only after quotes, line endings or indentation were
  levelled writes its new text the way the file is written. Curly quotes of the model went
  into code, CRLF lines into an LF file and spaces after tabs. Lines the edit does not
  change keep every byte. The same holds for `apply_patch`.
- `AGENTS.md`, `SYSTEM.md`, skills, commands and agent profiles in UTF-16, as Windows
  PowerShell writes them, or in an older encoding are read. They were left out without a
  word. A file of these that is no text is named at the start, by `rune ask` and by
  `rune doctor`, and so is an `AGENTS.md` that is a link out of its folder.
- An amount in a command file is no argument: `$20` came out as the second argument with a
  0 behind it, and `$5.50` refused the command. `\$` is a dollar sign.
- `rune permissions` says when a settings file could not be read. `--explain` answered
  "allowed" although the file might have refused it.
- A permission rule for a tool that does not exist, such as `Shel`, is named at the start, by
  `rune ask` and by `rune doctor`. It looked like a protection and did nothing.
- On Windows a saved permission rule shows and stores the folder as `C:\work\app`, not as
  `\\?\C:\work\app`, and a rule you write with `workspace = 'C:\work\app'` applies. It did
  nothing. `rune sandbox explain` names its folders that way too.
- Reading a named pipe or a device hung a session until it was killed.
- A rule for `Bash` or `Shell` did nothing without a word. It is one for the shell tool.
- With `cmd` as the shell, `git status` started a `git.exe` that lay in the project.
- In the Linux sandbox every command had an empty `/tmp` of its own, so what one command put
  there, such as the output of a test run, was gone for the next. The commands of a
  conversation share one, which others cannot open and which goes with the conversation. A
  folder in `/tmp` that `TMPDIR` names is there too, so `mktemp` works.
- `/cost`, `rune usage` and `--json` tell how many tokens Claude models spent on reasoning.
- A certificate that is not accepted, as behind a company proxy or with a wrong clock, and a
  proxy that wants a password were taken for a broken connection and tried ten times. They
  are explained at once, with what to do.
- On a full disk a session ended and lost the message. The message stays in the prompt, and
  the folder is named.
- `/undo` said that no turn changed files when the first checkpoint of a large project had come
  too late. It says that this turn cannot be taken back. The first edit now waits up to 15
  seconds for the checkpoint and says why.
- `rune connect anthropic --as work` says that new sessions start on that account, and how to go
  back.
- A model that cannot use tools is explained, with how to choose another.
- A session that is open in another window says so, and that `rune` alone starts a new one.
- On Linux and macOS a settings file written with an editor could not be changed by Rune, which
  ended a session that had just taken a key.
- `rune ask --jsonl` no longer fails a run that went well because its answer has more than
  about 340 KB. The last record held it three times.
- A tool of an MCP server without a description, which the protocol allows, no longer stops
  every run.
- A check is no longer called failed because of a `grep` that finds nothing after it on the
  same line. The model was told to fix tests that had passed, and the turn ended as
  `failed`. In `cargo build || echo failed` and `npx tsc; echo "exit $?"` it is judged by
  its own status, and a build that failed there no longer counts as passed.
- A mistake in `config.toml` or `.rune.toml` is shown with its line also when the file holds
  an unknown key as well.
- A very long run no longer grows by 12 MiB for each 1,000 steps: a turn held every result
  it had read until it ended. With a model that has no known price, such as a local one,
  each step also looked the price up again for every step before it, and all the earlier
  commands were read again after each step, so a run of thousands of steps became slower and
  slower.
- `!command` and `!!command` print what the command printed, the last 40 lines of it. Only
  its exit status was shown.
- The row of a failed command shows the end of what it printed, where the error is, not the
  command again. A search that finds nothing is `no match` and no failure.
- The lines an edit added and removed are counted as a diff shows them. Two small changes far
  apart in a file showed as hundreds of lines.
- In `auto` mode the text of a here-document is no longer taken for commands, so
  `cat > script.py <<'EOF'` is not refused for a line of Python in it. It still is judged
  as commands where something in the line could run it.
- `cd /c/work/app && rm old.txt` in Git Bash on Windows runs like `rm old.txt`, since that is
  the project itself. Models begin many commands that way, and their own temporary files
  stayed behind.
- A script that the model wrote to the temporary folder can be written again and removed
  there without a question. A file of anybody else in that folder still asks.
- A command that edits files and then runs the tests counts as checked. The model was asked
  to run them again, and the answer came twice.
- After an automatic check the model no longer answers it as if you had written it, and taking
  back a test of its own is no longer called a change to your tests.
- `rune ask` names a long command by its first line when the reviewer has looked at it.
  `--json` keeps the names of folders that look like keys.
- A command that keeps running and has printed more than 32 KiB, such as a development
  server, is heard again: `interact` gives what it printed since the last look. It gave
  nothing, and `wait_for` could match a line without showing it.
- `write_file` keeps the line endings of a file that ends every line with CRLF.
- Tool calls recovered from the text of a local model have ids of their own. An export
  showed one result under all of them, and old results were not cleared from the context.
- Every start, and every request of an editor session, walked the whole project,
  `node_modules` included, to find `AGENTS.md` files in subdirectories. Rune now
  looks for them only on the way to a path a tool touches. One beyond the first
  thousand directories is no longer missed, one added or edited during a session
  is sent as it is when its directory is first touched, and on Windows and macOS a
  path in another letter case finds it too.
- A picture in the project is shown to Claude, GPT and Gemini models when no list of models
  was ever downloaded, or the list does not have the model. The model was told only that
  there is one. DeepSeek's `deepseek-flash`, which takes pictures as well, had them taken
  out of its requests.
- `rename_file` can change a name in case alone.
- `/goal --judge`, which keeps working until the goal is met, was missing in `/help`, the
  command table and the README. They name it now, and REFERENCE.md says what ends it.
- Help and hints name what exists. Some pointed at sections of the README that had moved
  to REFERENCE.md. `/help` left out the keys of an approval and said that Escape stops the
  turn there, where it denies; `rune --help` did not name `-c` and `-r`; and hints named a
  setting, a variable and an address form that do not work.
- A patch that names one file in two ways, such as `src/a.rs` and `./src/a.rs`, keeps both
  changes. Only the last one was in the file.
- A file that a patch moves stays executable and keeps its encoding.
- When a subagent commits in its copy of the project, the agent that started it is told that
  the commit is gone and only the changed files came back.
- The terminal on the website shows the version it runs. It said 0.1.16.

## 0.1.18

### Added

- `RUNE_EXPERIMENT=contract=on` asks a turn that changed files and checked
  them, once before it finishes, to check what the request and the code's
  comments and docs state beyond the tests it ran.
- `ask --json` reports `verification_facts`: the check the verdict rests on, its
  exit status and whether it ran the whole suite, and the files changed after
  the latest check. In text mode at a terminal, one dim line under the answer
  says which check passed, failed or never ran.
- `bindings/ai-sdk`, a harness adapter that lets an app built on the AI SDK's
  `HarnessAgent` run Rune over `rune acp`, with streamed output, approvals,
  app-defined tools, steering and cancellation.
- `model_catalog = false` in the user configuration stops the automatic
  downloads of the public model catalog (the daily background refresh and the
  fetch when nothing is cached); `rune models --refresh` still fetches it.
- `packaging/render-manifests.py` writes an entry for the editor agent list
  (`acp/rune/agent.json` and a monochrome icon) from the checksums of a release,
  naming the archive for every platform. The release itself does not hold it.
- `rune acp` answers an editor even before a provider is connected: the
  handshake offers a login the editor runs in a terminal (`rune acp --login`
  connects a provider and exits), and session requests are refused as needing
  authentication until then. A configuration error still ends it at once.
- `examples/hooks/notify.py`, a notification hook that shows a desktop
  notification when a turn needs approval or ends, or pushes to a phone through
  an ntfy topic or a chat webhook named in its argv.
- A tool call a model writes as text, which local servers return when their
  parser does not match the model's template, now runs as a call instead of
  ending the turn: a `<tool_call>` object or a `<function=...>` block, with
  JSON arguments or `<parameter=...>` pairs, naming an offered tool. Prose
  that only mentions a tool stays text.
- A Network page in the documentation lists every host Rune can contact, when,
  what it sends and the setting that turns it off, and a check fails when the
  source names a host the page does not.
- A GitHub action in `packaging/github-action`: `mode: review` posts a pull
  request review with inline comments by severity, and `mode: issue` changes
  the code for an issue and opens a pull request with the run's steps and cost.
  Both run under `max-cost`, and a run that does not finish comments and fails.
- `rune ask --json` reports `counters`: the first request's input tokens,
  tool-result bytes, failed edits, refusals, polls of running commands,
  subagents, compactions and cleared results, so two configurations can be
  compared on what the harness did as well as on the outcome.
- `@rune-sh/web`, a browser and Node package in `packaging/wasm` that runs the turn loop as
  WebAssembly with no binary: `createAgent({ fetch, files, tools, model,
  instructions })` mounts an in-memory workspace, sends model requests through
  the given `fetch`, offers tools the caller runs (`name`, `description`,
  `inputSchema`, `readOnly` and an async `handler`) and streams each turn's
  events. The landing page's demo runs on the same modules. `cargo xtask web`
  writes the module into the package and prints its size.
- `rune-capi`, a C library (`include/rune.h`) that runs the protocol server in
  process: JSON-RPC messages go in through `rune_send` and come back through a
  callback, so C, C#, Swift, Go, Zig and Python `ctypes` hosts embed Rune with
  the same protocol `rune rpc` speaks.
- Embedding over `rune rpc` (the same server as `rune acp`): a client can give a
  session tools it runs itself (`_meta.rune.tools` on `session/new`,
  `session/load` and `session/resume`, called back with `_rune/tool/call`),
  steer a running turn (`_rune/session/steer`), read a session's state
  (`_rune/session/state`) and fork it (`_rune/session/fork`); `initialize`
  advertises these under `_meta.rune`. The Rust SDK steers a running turn and
  runs a step's read-only host tools at the same time.
- A Python package, `rune_agent` in `bindings/python`, and a Node session API
  (`createRune`, `tool`) that hold sessions with tools written in Python or
  JavaScript. `examples/` has working recipes: a CI job that fixes failing
  tests, a review bot, a ticket bot, an advisory pre-commit check, editor
  configurations for `rune acp`, and a loop over many repositories.
- `rune mcp call <server> <tool> [arguments-json]` runs one MCP tool from the
  shell with a session's configuration and trust rules. A server that stops is
  reconnected on the next call, a call that never reached it is sent again, a
  server that is gone is reported once and then skipped, and each server's tool
  list is cached so a slow server's tools are offered from the first request.
- Command tools: a program that reads its arguments as JSON on standard input
  and writes its result, defined in `[tools.<name>]`, `<config>/tools/<name>.toml`
  or, in a trusted project, `.rune/tools/<name>.toml`.
- Agent profiles: `.rune/agents/<name>.md` or `<config>/agents/<name>.md` set a
  model, effort, permission mode, tool allow list and instructions, chosen with
  `--agent <name>` or `/agent <name>` and listed by `rune agents`; the same files
  work as subagent roles.
- `rune skills list`, `rune skills add <git-url-or-path>` (shallow clone with
  hooks and filters off, `--ref`, `--project`, `--force`) and
  `rune skills remove <name>`.
- `rune session export <id> --html` and `/export html` write a session as one
  self-contained page, with tool calls folded and credentials removed.
- `@path#12-40` attaches those lines of a file, and `!!command` runs a command
  and keeps its output on the screen without sending it.
- Alt-E steps the effort through the levels the model accepts, and Ctrl-P
  switches models through the `model_cycle` setting or back to the previous
  model.
- The shell tool's `interact` takes `wait_for`, a pattern it waits for in new
  output, so a model starting a server waits for its ready line.
- In `auto` mode `rune ask` sends an action no rule decides to the reviewer
  model, which clears or holds it; a command that destroys data is never cleared
  this way.
- On Windows, commands run in Git Bash when Git for Windows is installed, else
  PowerShell; the `shell` setting (or `RUNE_SHELL`) picks `powershell`, `cmd` or
  a program. Commands handed to PowerShell or cmd are read by the permission
  rules like any other, and read-only commands of every shell are allowed by the
  built-in rules.
- `rune ask --jsonl` stamps every record with `t_ms`, the time since the run
  began; `--json` reports each tool call's `action` and counts the notes the
  harness added as `notes`. `bench/overhead/overhead.py` measures first-output
  latency and the time between steps from those stamps.
- `RUNE_EXPERIMENT=meter=on` adds a line after each step's tool results with
  the step, context, tokens, cost and time so far.
- `RUNE_EXPERIMENT=output_cap=on` keeps 8 KiB of a tool result or a command's
  output in the conversation instead of 32 KiB, with the rest still readable
  through its handle, unless a limit was configured. Off by default until a
  comparison decides it.
- `RUNE_EXPERIMENT=test_guard=on` asks a turn that removed or changed lines of
  an existing test file, once, to put them back unless the task asked for it.
- Accessible mode prints the plan as one line with every step, an edit's
  changed lines, and a `Summary:` line per turn, and offers only the hints that
  apply to typed lines.
- A turn a killed run left unfinished can be continued: resuming the session
  offers to continue it, and `rune ask --continue-turn <id|last>` does so
  headless. Calls that finished are not run again, and a call that was running
  is reported to the model as possibly unfinished. Sessions now save each
  step's tool results as the step ends.
- `rune acp` connects MCP servers a client declares over HTTP (with headers)
  and SSE, besides stdio.
- Four more themes, `ember`, `fjord`, `moss` and `dusk`, each with a dark and a
  light variant that meet text contrast rules a test checks.
- While subagents run, the status row shows `N agents`, and Ctrl-X lists them
  with state, time, tokens and task: Enter shows a child's live transcript, `k`
  stops that child alone and `s` sends it a steering line. A child's approval is
  labelled with its name.
- Custom commands fill `{{name}}` and `{{name:default}}` from `name=value`
  arguments, and get an argument hint from them when they declare none.
- `rune skills`, command tools and agent profiles are covered on the site's new
  Embedding and Use cases pages.
- While an approval or a question waits, the terminal's progress indicator is
  set to paused, which Windows Terminal shows on the tab and the taskbar.
- Prompt caching: Anthropic requests mark the tool list, the system text and the
  newest message with `cache_control`; Responses requests send a
  `prompt_cache_key` derived from the instructions and tools. The context meter
  counts cached input.
- Costs from the published prices of a cached models.dev catalog: the turn
  summary, `/cost`, the status row, the usage ledger and `ask --json`
  (`cost_usd`). `/budget <dollars>` and `session_spend_cents` stop a session at
  a spend limit.
- `rune bench` runs tasks in the Sutra task format and reports pass, time,
  tokens, cache share and cost; `bench/tasks` holds six harder tasks in four
  languages, each proven solvable by `python3 bench/kit/run.py validate`.
- Live turn rendering: narration and one row per tool call in the order they
  happened, a spinner with elapsed time, a summary line per turn, Markdown with
  aligned tables, highlighted code fences, and the lines an edit changed under
  its row.
- `/plan` (read-only, enforced by the session), `/effort`, `/permissions`,
  `/fork`, and an approval choice that remembers an exact, non-destructive
  action for the session. An edit awaiting approval shows the lines it would
  change.
- A turn that changed files and ran nothing to check them is asked once to
  verify; `ask --json` reports `verification` and an ordered `narration`.
- `[providers.<name>.headers]` adds headers to every request to a provider.
  Model and MCP requests use the proxy from `HTTPS_PROXY`, `ALL_PROXY` or
  `HTTP_PROXY` (never for loopback), and trust the certificate authorities in
  `SSL_CERT_FILE`.

### Changed

- `/quit` typed while a turn is still running or closing ends the session as
  soon as the turn finishes, instead of waiting in the draft for a second Enter.
- On Linux and macOS commands run through bash when it is installed, as the
  `shell = "auto"` setting always described, instead of `/bin/sh`, which is a
  smaller shell on Debian and Ubuntu where `[[`, arrays and `pipefail` fail.
- A deny or ask rule you wrote holds against a longer allow that is not an
  exception carved out of it: `deny git push *--force*` now refuses
  `git push origin main --force` even with `allow git push origin main*`, while
  `deny *` with `allow git status*` still allows the status. File rules ignore
  case on Windows and macOS, as their filesystems do, also hold for a path
  reached through a symbolic link, and on Windows for a name with the trailing
  dots or spaces Windows drops (`secrets./k.pem`).
- Reading or writing credential locations in the home directory (`~/.ssh`,
  `~/.aws`, `~/.kube`, `.netrc`, `.npmrc` and others) asks first, from the file
  tools and from commands that name them. The file tools run outside any
  command sandbox, so before this a model could read a private key without a
  prompt and send it to the provider.
- A passing check after the last change counts as `verified` only when it ran
  the whole suite. One that named tests, files or a package, or used a filter
  such as `pytest -k`, reports `partial`, and the turn is asked once to run the
  whole suite or say which tests it did not run.
- An existing test file cannot be overwritten until it has been read in the
  session; sending the refused write again no longer gets through. A turn that
  changed lines of existing tests is asked once to put them back unless the task
  asked for the change; this check is now on by default
  (`RUNE_EXPERIMENT=test_guard=off` turns it off).
- The `openai` preset speaks the Responses API, as documented, so GPT models
  keep their reasoning between tool calls and fast mode is available. A model
  or key stored for it by an earlier version is still found.
  `chat_completions` remains the generic dialect for compatible endpoints.
- Reasoning is sent back for DeepSeek, Kimi, GLM and MiniMax models on every
  route, including gateways, generic endpoints and local servers, not only on
  the vendor's own preset.
- Command rules saved by "always allow", and the built-in check rules, end in a
  space and `*`, and such a pattern also matches its words alone: `npx jest *`
  covers `npx jest` and `npx jest --ci` but never `npx jestx`. `npx tsc` is no
  longer allowed without asking.
- File edits ask before changing files a program later runs on its own: git
  hooks and configuration, CI workflows, editor and agent settings,
  `.mcp.json`, `.envrc` and `.rune.toml`.
- A project MCP server's approval covers its definition as it was approved; a
  changed command, arguments, environment or URL leaves it pending until
  `rune projects approve` runs again. An approval from an earlier version
  recorded no definition, so it needs that command once; the warning says so
  rather than calling the server changed.
- Windows up to 64,000 tokens hold back a quarter of the window for output, so
  a 32,000-token window compacts at 24,000 tokens instead of 16,000, and the
  compaction point never falls as the window grows.
- Old tool results kept for `read_tool_result` use less memory. A saved
  session keeps about 8 MiB of them in memory and reads older ones back from
  their files; a run that saves nothing keeps up to 16 MiB instead of 64 MiB.
- The web tools are on by default. `web_search` runs without asking;
  `web_fetch` asks before it reaches a domain the session has not approved,
  since a fetch can carry what the turn has read to any host, and `rune ask`
  refuses it unless a rule allows it. `web_tools = false` withdraws both, and a
  written `web_fetch` allow rule restores fetching without a question. Both
  descriptions are shorter, and the advertised schema ceiling is 9 KiB.
- A command that changes things beyond undoing, such as a deletion or a push,
  runs only after `y` and then Enter, so a held key cannot approve it.
- Permission rules someone wrote (user, project, session and remembered grants)
  now outrank the built-in rules, so a project rule that refuses a command wins
  over a built-in rule that would allow it.
- A refused call tells the model which part of the command no rule allows.
- Menus and pickers match the letters typed in order, ranked by how well they
  match, so `/ts` offers `/tasks` and `gpt5` finds `gpt-5.1`.
- A user_prompt hook may rewrite the prompt with `{"prompt": "..."}`; later
  hooks see the new text and the session names the hook that changed it.
- `rune models --refresh` prints the refreshed list and `rune connect --json`
  with no name lists the presets.
- Paths are shown without the Windows `\\?\` prefix.
- A connection refused by a local server fails at once with a hint instead of
  retrying, and `rune ask` says on standard error when it retries a request.

- `edit_file` writes inserted lines with the line ending of the line they land
  in, so an edit of a CRLF file no longer leaves LF lines in it; text that
  carries its own `\r` is written as given, and an edit that only changes line
  endings must match exactly. A file's UTF-8 byte order mark is kept through
  edits and `write_file`.
- A missed `edit_file` says when `new_string` is already in the file, or quotes
  the file's closest lines with line numbers so the next attempt can copy them,
  with a note when the only difference is tabs against spaces; it quotes nothing
  from a file the model could not read without approval. An ambiguous edit names
  the line of each match and the line before it.
- `edit_file` accepts an `old_string` that differs from the file only in line
  endings, typographic punctuation and spaces (curly quotes, dashes, no-break
  spaces) or, for whole lines, trailing whitespace or indentation, when it
  matches exactly one place that way (an indentation match re-indents the
  replacement to the file's indentation); the result names the
  normalisation, and every byte outside the match is written as it was.
- `rune ask` has no step cap unless one is set; `--max-steps N` sets one and `0`
  removes it. A capped run's last request forbids tool calls and asks for a
  final answer, which plain output now prints. A subagent that reports on its
  last step returns that report instead of failing.
- A run that fails after its first completed request reports its usage, steps,
  tool calls and text in `ask --json` instead of zero steps and no cost.
- `rune ask` compacts a long run before it reaches the context window, as the
  interactive session does, and counts the summary requests in its usage and
  cost.
- Releases include static Linux binaries for x86_64 and aarch64 (musl), which
  run on any distribution, including Alpine, and need no CA package.
- Sandboxed commands can write the build tools' caches under the home
  directory (`~/.cache`, `~/.cargo/registry`, `~/go/pkg/mod`, `~/.npm` and
  others), replaceable with `sandbox_cache_roots`; protected and credential
  directories are refused. `allow_unsandboxed = true` in the user configuration
  replaces the per-run flag, and the footer and `rune status` show when
  commands run without a sandbox.
- A refused command in a container says it looks like a container and to pass
  `--allow-unsandboxed`, and a missing or blocked bubblewrap is named in plain
  words. `RUNE_ALLOW_UNSANDBOXED=1` is the environment form of the flag.
- `--network`, `RUNE_NETWORK=1` or `shell_network = true` lets sandboxed shell
  commands use the network, and `/network on|off` switches it in a session;
  `--offline` still wins and a repository cannot grant it. A command that fails
  on a blocked connection says how the user can allow it.
- Shell commands receive the build and test variables a task sets (`CI`,
  `PYTHONPATH`, `NODE_PATH`, `LD_LIBRARY_PATH` and more), `shell_env` and
  `RUNE_SHELL_ENV` pass others by name or pattern, credentials stay withheld,
  and pagers, git credential prompts and progress bars are off by default.
- `rune ask --json` reports `stop_reason`, and a run ended by a limit (steps,
  output tokens, time, spend, objective budget) now exits 3 with its answer,
  not 1, so a script can tell a limit from a failure. `rune help ask` lists
  the exit codes.
- A signal stops `rune ask` cleanly: SIGINT, SIGTERM or SIGHUP cancels the
  run, ends every shell session it started, records the session and prints the
  result, exiting 130 or 143, instead of leaving commands running.
- `rune ask` and `rune review` tell the model, after the prompt, that nobody can
  answer questions in this run, so it decides and continues instead of waiting.
  The system prompt is unchanged.
- `rune ask` writes its session while it runs, so a run that is killed or
  times out keeps every completed step for `rune session export`. Harness notes
  such as the last-step note are no longer written to the saved session.
- `rune ask` runs independent read-only calls in one reply at the same time, as
  the interactive session does (`parallel_tool_calls` still caps them).
- `rune ask --jsonl` streams tool calls, tool results, per-step usage and
  cost, reasoning, retries and compactions with timestamps; the `start` record
  gains `schema` 2, the session id, model, provider, workspace and version, and
  a `prompt` record follows it.
- `rune ask --timeout SECONDS` and `--max-cost USD` stop a run at a wall-clock
  or estimated spend limit, reporting what it did so far. Models can declare
  `prices` in configuration for endpoints the catalog does not price.
- When a provider rejects a request as longer than the context window, the
  interactive session, `rune ask`, the ACP server and an SDK agent with
  `auto_compact` compact the conversation and send the step again, up to twice,
  without using a provider attempt. Otherwise the error says to start a new
  session or lower the size of tool results.
- The ACP server compacts an editor session automatically before it outgrows
  the model's window; images attached to the current prompt are kept. The SDK
  offers the same as an option (`AgentOptions.auto_compact`, with
  `context_window`), off by default.
- A call that already failed the same way `max_consecutive_tool_failures` times
  is refused with a nudge and the turn goes on; sending it again after two
  refusals stops the run as `stalled`, instead of the turn ending at once.
- A 1,000-step `rune ask` run uses about a quarter of the CPU it did: the saved
  session is written with one sync instead of one per event, and each request is
  serialized once instead of twice.
- The startup work budgets for `--version` and `--help` are 2 ms each, down from
  5 ms and 8 ms.
- The tool schemas sent with each request fell from 17,379 to 9,154 bytes in
  the interactive default, and tools this host cannot run are no longer offered.
  The instructions are byte-stable for a session, so the cached prefix holds.
- Shell output keeps its head and tail. A finished test run leads with its
  parsed counts, and a repeat of the same test command shows only what changed
  since the last run, with the full log one `read_tool_result` away.
- A read, list or search repeated in a turn with nothing changed since is
  answered from the earlier result instead of running again, and so is a test,
  build or lint command. A file read again in a later turn is answered the same
  way while the file is byte for byte unchanged. Asking a second time runs it.
- Anthropic output is no longer capped at 8,192 tokens when the catalog knows
  the model's limit, and a reply cut off before it said anything is asked for
  once more.
- In auto mode, routine test and build commands for common ecosystems run
  inside the sandbox without a prompt, so a headless run can verify its work.
- The embedding SDK runs the same turn loop as the terminal and `rune ask`,
  through the embedder's `HostFetch` and tools. A turn whose host tools named
  `write_file`, `edit_file` or `rename_file` changed something and ran no check
  is now asked once to verify, as elsewhere; `verification_reminders = 0` turns
  that off. Unknown tool names are reported as refused calls.

### Fixed

- On Windows under Git Bash, `~` in a file path or a file rule expanded to the
  shell's `/c/Users/...` home, which Windows cannot open. It now expands to the
  Windows home directory.
- The OpenCode Go preset sent the same session header, `rune`, for every
  conversation of every user, although the gateway routes and caches by it. Each
  Rune process now sends its own random value.
- An MCP server that stopped during startup or a call was reported without
  its reason. The error now ends with the last of what the server printed, such
  as a missing token, with configured secrets redacted as before.
- A model response that started streaming and then went silent held the turn
  until the total deadline, ten minutes by default. It is now cut after
  `provider_idle_timeout_ms` (five minutes) without bytes, keeping what
  arrived, and retried.
- `rune connect openai --model <id>` failed with "this provider has no default
  endpoint".
- A long turn stopped getting tool results once it had used its result budget,
  even after compaction had freed it; the model then saw empty results. Long
  runs of small tool calls also compacted again at every step.
- On Anthropic, compaction re-read the whole conversation at the full input
  price instead of from the cache.
- An MCP server that sent a request during a call (`ping`, `roots/list`)
  aborted or stalled the call; over HTTP, servers that keep a session rejected
  every request after the first.
- A response whose tool call had no identifier, or named the tool only in a
  later chunk, failed; so did a reply of reasoning alone.
- An empty 400 response to a small request was treated as a context overflow,
  compacting the conversation for nothing and shrinking the window used for
  every later request.
- `rune uninstall` removed the binary it was started from even for a
  development build, and with `--yes` would remove whatever directory
  `RUNE_HOME` named; it now refuses both.
- On Linux, the sandbox helper (`bwrap`) is looked up only in absolute `PATH`
  entries outside the workspace. A repository
  that shipped its own `bwrap`, with `.` or a relative directory on `PATH`,
  could otherwise have had it run outside the sandbox for every command.
  Run from `/` or from the home directory, Rune still finds the system helper.
- An ACP client that stopped sending while a prompt ran could miss that
  prompt's answer: the server could stop before writing it. The answer is now
  written first, and a prompt arriving meanwhile waits for it.
- An editor or SDK connected over ACP now sees what a built-in tool returned
  (a command's output, a file's text) on the call's completed update, as a
  replayed session already showed, rather than only that the call completed.
- In a small context window, a long turn no longer compacts at nearly every
  step. A compaction kept a fixed 20,000-token tail, which in a 32,000-token
  window left the conversation just under the trigger, so the next result
  crossed it again; the kept tail is now at most 30% of the trigger, and a
  scripted 60-step run in that window compacts 12 times instead of 49.
- The npm package that `packaging/render-manifests.py` writes now carries
  `bin/download.mjs`, which its launcher loads; it listed the file but left it out,
  so the package would have failed on its first run. It is not published on npm.
- "Always allow in this project" for an interpreter running a script saves a
  rule that names the script, such as `python scripts/check.py*`, rather than
  `python*`, which would also have allowed `python -c` with any code. `cmd /c`,
  `powershell -Command` and `-EncodedCommand` and `php -r` save no rule at all.
- On Windows with Git Bash, a command that discards output the `cmd.exe` way
  (`2>nul`, `> NUL`) no longer leaves a file named `nul` in the project that
  Explorer and `del` cannot remove. The redirect goes to `/dev/null`, and the
  result says so, so the model writes it that way.
- On Linux, a command a turn left running, such as a dev server or a watcher,
  is no longer killed when the turn ends in the terminal. The sandbox asks for
  the command to die with its parent, and Linux counts the thread that started
  it as that parent; commands are now started from one thread that lives as
  long as Rune.
- Interrupting a turn while the provider has not answered yet stops it at
  once.
- A shell call that names a command but no `action` runs it, where the tool
  takes an action.
- MCP servers and plugins on Windows end with their whole process tree, even
  when Rune itself is killed.
- `rune doctor` reports update availability, network reachability under the
  sandbox, and the state directory without creating it.
- A sandbox refusal that carries guidance keeps the override hint.
- `rune upgrade` on a Linux build linked against glibc installs the static
  release archive.
- A piped session keeps the script behaviour the terminal tests rely on.

## 0.1.17

### Changed

- `pty: true` on the shell tool is Linux-only and is now refused before the
  command starts, with a hint naming the alternatives (`interactive: true` for
  piped input, or a Linux host for a controlling terminal). The README says the
  same, and the terminal replay tests are described as what they are: Rune's own
  interface, not shell-tool PTY support elsewhere.

- Remembered permission grants are matched literally. A grant remembered for one
  command no longer covers a different command that merely begins the same way.

- The fixed per-turn prompt cost is measured and reduced, and the same number the
  gate enforces is the one the budget prints.

### Fixed

- An operation the platform cannot perform is refused with the path and the cause
  rather than surfaced as a generic I/O failure.

- Startup work is measured against a real baseline process on Windows, where
  there was none, so the cost of the operating system starting a process is no
  longer charged to Rune's ceiling. When no baseline can be measured the gate
  fails instead of reporting raw latency as work.

- Windows fixtures keep the system directories Winsock loads its providers from,
  and keep `PATH` for the fixtures whose child runs an external program such as
  `git`. The Windows job passes end to end.

- Tests no longer depend on the speed of the machine, on how the runner spells a
  line ending, or on the spelling of a path: fixtures that drive a terminal
  service it while they wait, and comparisons of a path ask the filesystem
  instead of comparing text.

- The dependency advisory gate is clean after rustls 0.23.45 to 0.23.46.

## 0.1.16

### Added

- Native Rust MCP hosts can complete OAuth through `LoopbackAuthorization`:
  ephemeral loopback callbacks check generated state and exchange codes with
  S256 PKCE. Matched callbacks are single-use, including failed exchanges.
  `OAuthTokenStore` stores bounded tokens atomically in private files bound to
  resource, issuer, and client, with redacted diagnostics. Hosts supply client
  registration and browser launch; the CLI does not yet offer OAuth login.

- `/goal --budget <tokens> <objective>` sets an explicit objective token budget.
  Accounted input/output usage persists across resume and compaction. Conversation
  requests, retries, delegated children, and summaries stop requesting further
  model continuation once the budget is exhausted. `/goal` shows usage and
  remaining tokens; missing provider counts use byte estimates.

- Windows releases use reproducible Deflate ZIP archives containing `rune.exe`.
  `rune upgrade` verifies and extracts their executable before replacing a
  stopped target. Windows CI extracts a release, runs its version command,
  upgrades a disposable old executable, and runs the new version.

- macOS release staging supports certificate-pinned signing with hardened runtime
  and a secure timestamp. Signed manifests publish the identity, and
  `cargo xtask verify-release <manifest-path> <certificate SHA-1>` checks the
  archived signature and rejects tampered code even with recomputed checksums.
  A manual macOS workflow imports signing credentials into a temporary keychain
  and uploads verified signed artifacts.

- Release manifests publish the target's uncompressed executable size and hash,
  raw startup samples and distribution statistics, measurement host and method.
  `cargo xtask benchmark <executable-path>` repeats the method on an extracted
  artifact. CI uploads measured native releases for Linux, macOS and Windows.

- Linux shell calls can set `pty: true` for a controlling terminal, send input
  with `interact`, and resize with paired `rows` and `cols` (initially 24 by 80).
  PTY output merges stdout and stderr under the existing byte cap. Stop,
  cancellation, and handle cleanup end the supervised process group; sandbox
  policy, environment filtering, and resource ceilings still apply.

- ACP accepts inline PNG, JPEG, GIF, and WebP image blocks for the session's
  selected model, including retries and tool follow-ups. Image advertisement
  follows dialect support; unsupported dialects return a named `unsupported`
  error. Prompts accept up to 16 images within the 8 MiB frame cap, validate
  MIME types and base64, and retain image bytes only during that prompt.

- Node `askStream` exposes ask JSONL events through a pull-based async iterator,
  including incremental text and a validated final result. Record and combined
  output byte caps bound buffering; abort, timeout, and early iterator exit stop
  the subprocess, with SIGKILL after a two-second grace if needed.

- Rust SDK `Agent::diagnostics` exposes effective SDK limits, their configuration
  layers and host/default origins, dialect capabilities and input provenance.
  The serializable snapshot makes no network requests and excludes credentials,
  endpoint URLs, model identifiers, instructions, tools, and conversation data.

- Rust SDK `HostFetch::post_with_context` receives per-attempt cancellation and
  absolute response-head and total deadlines. Cooperative hosts can stop silent
  sends and body reads, including when decoding ends before the total deadline.
  Existing host fetch methods remain compatible.

- Interactive `subagent` calls can select a project role with `agent`, loading
  instructions and an explicit tool allowlist from `.rune/agents/<name>.json`.
  Role tools intersect inherited read-only tools and remain subject to parent
  policy. Unsafe paths, linked definitions, oversized files, and fields that
  attempt to configure commands or permissions are refused.

- User configuration can define a named `post_tool_hook` observer that receives
  each finalized tool result once as a bounded, redacted JSON event. Supervised
  deadlines and cancellation stop hook processes; failures warn without changing
  tool results. Project files cannot enable the hook.

- User configuration can define a named `pre_tool_hook` command to veto
  policy-approved tool calls in interactive sessions, ask, review, and delegated
  children. Vetoes preserve the call/result pair and report the hook's reason.
  Hook commands use supervised execution with cancellation, a deadline, and
  bounded output; failures hold the tool call. Project files cannot enable hooks.

- `rune mcp import claude-desktop <file>` prints a validated project config for
  review from local stdio `mcpServers` entries. It preserves commands, arguments,
  and environment values without executing commands or writing trust records.
  Saving the output as `.mcp.json` retains the normal project trust requirement.

- Native Rust MCP hosts can preflight OAuth discovery metadata with
  `mcp::oauth::ProtectedResourceMetadata`. Resource and issuer identifiers must
  match exactly; authorization, token, and registration endpoints require HTTPS
  or loopback HTTP. Validated endpoints are exposed only after all checks pass.
  Discovery and client registration remain host responsibilities.

- `rune permissions --simulate <file>` dry-runs a recorded JSON sequence of
  tool names and permission targets. Text and JSON reports preserve call order
  and name the deciding rule, layer and outcome for every call without executing
  tools or writing approvals. JSON also shows mode overrides and considered rules.

- `rune review` can use read-only tools in the bounded host loop. The named
  `read-only review` rule refuses file mutations, shell commands, and skill
  installation before normal permission evaluation, including in full-access
  mode. Reads remain subject to the configured policy, and tool results are saved.

- Models can call `syntax_diagnostics` for one Rust file and receive syntax
  messages with file, line, and column from local `rustfmt`. The checker runs
  under process supervision with cancellation, a 30-second deadline, resource
  limits, and bounded output. It leaves files unchanged and skips child modules.

- Models can call `update_plan` to replace a bounded in-memory step plan with
  pending, in_progress, and completed statuses. Changed snapshots produce
  versioned status events, including `plan_updated` in `rune ask --jsonl`.
  Duplicate steps are refused, identical retries keep the version, and workspace
  files are unchanged. Plans last for the live conversation and reset on reopening.

- `rune ask --image <path>` attaches local PNG, JPEG, GIF, or WebP images to the
  selected model's user message, including subsequent tool steps. Repeatable
  attachments are bounded to 16 files and 8 MiB total; oversized input returns
  `too_large` before upload. Image bytes are retained only for the ask turn.

- `rune usage export` writes retained usage records as stable, versioned JSONL,
  with an optional `--period` filter. Main, permission review, and vision usage
  keep their recorded model, timestamp, request counts, and reported values;
  missing measurements stay absent and cost strings retain their precision.

- `rune session fork <last|id> --at <seq>` creates an independently resumable
  saved branch through an inclusive event boundary, with recorded provenance.
  Unanswered tool calls and partial result groups are refused; the original
  session history and workspace files stay unchanged.

- `/undo preview` shows affected paths and per-file diffs before restoring the
  session's file changes, without changing file bytes or the mutation journal.
  Created files and rename paths are included; binary changes show byte counts.

- `/pin <constraint>` and Rust SDK `Agent::pin_constraint` keep explicit user
  constraints verbatim in subsequent provider requests across repeated
  compaction and session or checkpoint restoration. `/pin` lists current pins;
  `/new` starts without them. Pins count toward request capacity.

- Rust workspaces receive a bounded repository symbol map with declaration and
  lexical reference locations, refreshed before model requests after edits.
  Ignore rules exclude files; scan and output caps mark incomplete maps.
  `repository_map_bytes` defaults to 8192 bytes and zero disables the map.

- Rust SDK hosts can call `Agent::compact` with their own synchronous summarizer.
  It preserves recent tool pairs, provider replay data, usage, and checkpoint
  restoration. Failed or unusable summaries leave the conversation intact;
  closed agents and running turns refuse compaction.

- `rune capabilities` checks dialect support for effort, images, tool streaming,
  fast mode, and routing before a turn, with text or JSON context provenance.
  Unsupported selections fail preflight and are refused before HTTP requests.
  Offline checks use configuration and cached capacity without a completion.

- `rune connect ollama` imports a local endpoint without storing a credential.
  Model discovery uses its native `/api/tags` and `/api/show` endpoints, reports
  the endpoint and context-field provenance in terminal and JSON listings,
  and skips remote catalogs. Requests use the existing Chat Completions dialect.

- `rune connect gemini` selects Google's native Generate Content API, using
  `GEMINI_API_KEY` or `GOOGLE_API_KEY`. Streaming text, function calls and
  results, thought signatures, reported usage, and cancellation work through
  the shared transport. The Rust SDK exposes `Dialect::Gemini`.

- User config can explicitly select `anonymous = true` for loopback model
  endpoints. Connecting, listing models, and completing requests skip credential
  lookup and storage and omit authentication headers. The Rust SDK provides
  `Agent::new_anonymous` for the same mode.

- Unix release archives have a documented checksum, install, and uninstall
  path. CI runs those commands in a disposable prefix, checks the installed
  version, and verifies that configuration, credentials, and sessions survive
  unchanged.

- Linux CI requires a live sandbox smoke check that refuses a socket connection
  while allowing source editing, with working network controls. Missing or
  unusable isolation fails declared runners and is reported explicitly locally.

- `rune completion bash` generates a script for Bash to complete all declared
  commands, aliases, global flags, and command flags from the shared command
  table, including `resume`. Generation needs no configuration or network.

- The shared host turn loop stops before executing a duplicate after three
  consecutive failures of the same tool name and exact argument string. The
  `limit_exceeded` error names `max_consecutive_tool_failures`; configure that
  limit to change the cap or use `off` to disable it.

- `rune ask --jsonl` streams flushed `start`, `text_delta`, and `final` JSON
  records, with step boundaries and retry resets. Records are bounded to 1 MiB,
  deltas are split at UTF-8 boundaries, and diagnostics stay on stderr.
  An oversized final result emits a `too_large` failure and exits 1.

- `rune ask` executes allowed built-in tools through the shared host loop and
  sends their results in subsequent requests. A positive `max_agent_steps`
  bounds the turn; otherwise ask uses 16 steps. Cap exhaustion exits 1 with
  `limit_exceeded`, while JSON reports actual tool statuses and summed usage.
  Saved exchanges include the tool calls and results.

- CI compares release binaries and archives from two independent clean builds
  in scratch target directories, failing if either pair of SHA-256 hashes differs.

- CI builds `rune-web` for `wasm32-wasip1` and runs a configured fixture prompt
  through its exported WASM boundary, checking the provider request, streamed
  answer, and successful completion without a live provider.

- CI runs `node --test bindings/node/test.mjs` with Node.js 22 on pushes to
  `main` and pull requests, failing the fast job when the binding contract breaks.

- CI checks the dependency advisory and license policy in `deny.toml` with
  `cargo deny check` and verifies that scratch policy violations are rejected.
  The existing `webpki-roots` 1.0.9 trust-store data has a license exception
  limited to that crate and version.

- The Node binding accepts `provider` and `offline` options for `ask`, passing
  `--provider <name>` and `--offline` before the command name.

- ACP negotiates protocol version 1 and requires compatible initialization
  before session methods can run. Unsupported versions receive the supported
  version but leave sessions blocked until a version 1 retry; malformed versions
  and repeated initialization after success receive explicit protocol errors.

- ACP bounds unanswered client permission requests with
  `acp_permission_timeout_ms` (120000 ms by default). Expiry returns a `timeout`
  prompt error without executing the tool; later prompts still work on the same
  connection and late approvals are ignored.

- `rune mcp check [server] [--json]` reports negotiated protocol, discovered
  tool names, warnings, timeouts and timeout outcomes without a model request.
  It respects project trust and offline settings, closes connections, and exits
  unsuccessfully when a selected server cannot connect.

- `rune mcp list --json` reports project MCP declarations, transport, trust,
  enabled/required flags and every eligible server's startup result. Required
  failures do not hide later servers. Pending and rejected servers stay blocked;
  offline listing skips remote servers. Reports omit transport secrets and redact
  configured secret values from startup errors.

- The footer and `/status` label provider-reported context counts distinctly
  from byte-derived estimates, including before the first response and when a
  provider omits token usage. Resume estimates retain their saved-history source.

- `/compact preview` reports exact conversation record counts to summarize and
  retain using the manual compaction plan, without model requests or history
  changes, including offline sessions.

- `rune session <last|id> --search <text>` searches saved messages, tool records,
  and summaries, including original records removed from context by compaction.
  Text and JSON results preserve original event content, sequence positions,
  schema versions, and timestamps.

- `rune sessions --search <text>` finds case-insensitive literal fragments in
  current session titles and recorded user messages, with workspace scoping,
  pagination, and JSON output preserved.

- `rune session export <last|id>` emits stable, ordered JSONL event records with
  saved schema versions and timestamps, excluding credentials, metadata, and
  transport headers. Recorded message and tool content is preserved.

- Native turns execute eligible read-only calls at the front of a tool batch
  concurrently, up to `parallel_tool_calls`. Mutations and subsequent calls run
  in order after those reads finish. Retained-result readers stay sequential to
  preserve spill dependencies and the remaining turn budget. Hosts opt in with
  a thread-safe executor; WebAssembly turns keep executing calls in order.

- `git_diff` inspects staged or unstaged tracked changes under the workspace.
  Output caps include the view label and truncation marker. Inspection disables
  external diff commands, text conversion, clean filters, and optional index
  writes. Partial-clone configurations are refused to prevent implicit fetches;
  untracked files and submodules are excluded.

- `create_directory` creates nested directories within permitted workspace roots,
  with policy checks and bounded summaries. Existing directories succeed without
  changes; files and paths outside permitted roots are refused. Each call creates
  at most 128 missing directories and accepts paths up to 16 KiB.

- `rename_file` moves a file within permitted workspace roots. Policy checks
  both paths; existing destinations, symlinks, and directories are refused.
  A successful rename reports one tool mutation and can be undone with `/undo`.

- `edit_file` accepts an `edits` array of up to 128 literal replacement hunks.
  Hunks run in order against earlier results and commit in one atomic write.
  A missing or ambiguous hunk leaves the entire file unchanged and returns a
  repair hint identifying the failed hunk. Single-replacement calls still work.

- Provider retries show the next attempt, attempt limit, and pending delay in
  the existing terminal status row. The delay disappears when the retry starts.

- In the transcript viewer, Tab/Shift-Tab selects a tool and Space collapses or
  expands its preview. Requested expansions show up to 16 KiB and 200 wrapped
  content rows, preserving surrounding entries and the composer draft.

- `/help` lists active composer, menu, and transcript bindings, cancellation
  precedence, and bracketed paste behavior. Line-input sessions describe their
  input mode.

- `--ascii`, `RUNE_ASCII=true`, and profile `ascii = true` select ASCII terminal
  decorations, including code continuations, history previews and prompt echoes.
  Status, selection markers, and tool summaries stay ASCII; message text keeps Unicode.

- `--theme high-contrast` selects bright themed foregrounds on explicit black,
  with a documented 7:1 contrast target for every palette pair in truecolor and
  256-color output. Footer metadata stays bright; `NO_COLOR` suppresses colors.

- `--accessible` provides line input and append-only screen reader transcripts
  with explicit speaker labels, completed replies, numbered questions, and
  permission prompts. Saved sessions replay in the same format without cursor
  movement or rewritten status rows.

- Ctrl-R searches workspace prompt history by a case-insensitive substring.
  Enter or Tab restores the selected prompt without submitting; cancelling
  preserves the draft and caret, and restoration is undoable.

- Tab completes workspace paths in idle prompts, quoting spaces and shell
  metacharacters as one selection. Multiple matches use Up/Down and Tab or
  Enter; completion stays inside configured workspace roots and is undoable.

- Ctrl-G edits the draft in `VISUAL`, `EDITOR`, or `vi`, then restores terminal
  input and reloads the saved text. Failed edits preserve the draft and caret.

- Alt-Enter inserts a newline at the composer caret. Enter submits the whole
  prompt with its newlines preserved.
- Multiline drafts display on separate rows with the caret on the edited line,
  including while a turn runs. Tall drafts scroll to keep the caret visible.

- Interactive assistant text is durably journalled before display. After process
  death, resume restores the partial answer once with an interrupted boundary
  and leaves the turn unfinished.

- Interactive resume replays saved user and assistant exchanges before the first
  input, preserving them in terminal scrollback.
- Ctrl-O opens a scrollable full transcript snapshot, including recorded tool
  calls and result bodies. Escape or Ctrl-O returns to the same draft and caret.
- Fenced code preserves indentation and spaces while streaming and in the
  finished transcript. Long lines wrap with an indented `↪` continuation marker
  (`>` with `--ascii`);
  code tabs use eight-column stops and wrapping adapts to terminal resizing.
- `rune sandbox explain` previews a shell command without executing it, showing
  the backend, writable roots, network policy, protected paths and their sources.
  It reports refusal or unsandboxed fallback when enforcement is unavailable.

- CI replays the actual Rune process in Unix PTYs and compares captured grids
  for long drafts, 12-column output, short menus, and draft resizing. The gate
  checks caret positions and that narrow output survives in scrollback.
- Models can read retained tool output with `read_tool_result`, paging by byte
  offset until EOF. JSON page metadata and escaping fit within the tool cap and
  the turn's remaining result budget; handles stay scoped to the live conversation.
- A running turn can be steered from the keyboard. Enter sends what was typed to
  the turn at its next step, Escape twice cancels it, and Control-C clears a
  typed line before cancelling. A cancelled or failed turn ends that exchange
  and returns to the prompt instead of ending the session.
- The landing page runs the harness itself, compiled to WebAssembly, against
  files held in the page: with a scripted model, a model running in the browser,
  or an endpoint the visitor names.
- A known provider is reached at its published endpoint when no `base_url` is
  configured, so `RUNE_PROVIDER=opencode-go` is enough on its own.

### Security

- Sandboxed commands protect `.git/config` and hooks in nested repositories
  throughout the workspace and additional writable roots on Linux and macOS.
  Normal source files remain writable, and sandbox explanations include these
  nested protections. Discovery refuses directories it cannot inspect.
- On macOS, sandboxed commands cannot create a previously absent `.git/hooks`
  directory in a repository at a writable root. The hooks destination is denied
  using its resolved `.git` parent; other Git metadata and source files remain
  writable. Sandbox explanations include the absent hooks destination.
- On Linux, sandboxed commands cannot create a previously absent `.git/hooks`
  directory in a repository at a writable root. Its existing `.git` parent
  stays read-only while hooks are absent, also blocking index and lock writes;
  source files remain writable. Sandbox explanations report the parent rule.
- `Endpoint` debug formatting redacts the provider credential.
- `rune upgrade` creates a unique staging file exclusively, so a preexisting
  staging symlink cannot overwrite another file or become the installed binary.
- Commands receive an allowlisted environment and no longer inherit the
  provider credential. They run with CPU, process, and file size ceilings.
- A sandboxed command can no longer read or write the credential stores under
  the home directory, including the state directory that holds Rune's own
  credential and transcripts, or write a repository's `.git/config` and hooks.
- Path containment is checked where links lead, and `write_file` and
  `edit_file` are held to the same roots as reads.
- A shell rule is judged against every command a line runs, so `ls; rm -rf .git`
  no longer matches an allow for `ls*`.
- Native web fetch checks every redirect hop and its resolved addresses before
  connecting, then connects only to those vetted addresses. Private destinations
  still require `allow_private`. Proxy requests are refused unless `NO_PROXY`
  permits a direct connection, because proxy DNS can bypass address vetting.
- Web fetch refuses abbreviated private IPv4 addresses such as `127.1`,
  `127.0.1`, and `10.1` before calling the backend, unless `allow_private` is true.
- Model output is stripped of terminal control sequences while it streams.

### Fixed

- A grant remembered from an approval prompt matches the exact scope that was
  shown. Approving a file named `foo*` no longer approves `foobar`, and a
  bracketed name is matched literally. Grants remain session-scoped, and a
  pattern built directly, as a configured rule is, still matches as a glob.

- The WASM page bridge checks staged response heads and shell replies against
  `max_bridge_bytes` (default 1 MiB) before allocating or copying host bytes.
  Oversized replies report a transport error or a failed shell result instead
  of attempting an unbounded allocation.

- The WASM page bridge rejects body lengths larger than the supplied buffer
  capacity with an `InvalidData` I/O error before consumers slice the buffer.
  The failed response handle is released and the page receives a named
  `transport_failure` error.

- Review test fixtures fail explicitly when Git initialization, staging, or
  commit setup fails, reporting the command, exit status, stdout, and stderr.
  A failed initialization can no longer pass as an empty repository test.

- A zero configured `context_window` produces an `invalid_field` diagnostic
  naming the model's field and is ignored. The session uses the endpoint's
  reported capacity or the default window instead of a zero-capacity budget.

- Manual and automatic compaction reject summaries stopped at the token limit,
  even when they contain usable text. An explicit incomplete-summary error keeps
  the original history intact and blocks the pending automatic request.

- Interactive sessions connect trusted, enabled project stdio MCP servers,
  advertise their discovered schemas, and execute model calls through the
  existing permission checks. Startup and calls obey MCP timeouts, cancellation
  stops pending calls, and session exit terminates the children. Optional startup
  failures are notices; required failures stop startup.

- Interactive sessions also connect trusted, enabled project HTTP MCP servers
  online, advertise their schemas, and dispatch calls through permission checks.
  Offline mode skips HTTP before credential expansion or requests, including
  loopback endpoints. SSE remains outside the interactive tool surface.

- `vision` uses the profile's `vision_model` with the active provider endpoint
  and credential in interactive sessions, ask, and ACP. Permitted workspace
  images reach the host as bounded inline bytes, and their analysis returns to
  the calling model. Every batch path is checked before upload. Unconfigured
  and offline runs explicitly advertise vision as unavailable. Session image
  IDs remain unavailable in this host.

- Interactive sessions and `rune ask` connect `capability_search` and `skill`
  to discovered workspace and user skills. Search returns declared names and
  loadable locations; loading returns exact instructions within `skill_file_bytes`
  and refuses oversized files.

- Interactive `subagent` calls run one synchronous child with separate history
  and return its result to the parent. Children use only inherited, advertised
  read-only tools under the parent's permission policy, with at most 16 model
  steps (or a smaller parent cap) and the configured child-count limit. Project
  roles can narrow the tool set; child messages and nested delegation remain
  unavailable.

- `rune ask` honors `provider_max_attempts` through the shared bounded retry
  policy, including `Retry-After` and configured request deadlines. Rejected
  credentials stop immediately, and retries do not consume extra model steps.

- `rune ask` includes the resolved instructions from `rune prompt --show` in
  every request, including workspace rules, system prompt overrides, and
  configured instruction limits.

- The model picker accepts unknown tagged IDs such as `qwen3:latest` and sends
  the chosen ID unchanged. Empty and malformed typed IDs are refused.

- Custom-tool permission targets resolve through the executing host's registry,
  so explicit target denials prevent execution, including when a custom tool
  replaces a built-in name.

- Session-tree previews and branch summaries escape newlines, control characters,
  and Unicode line separators, keeping each preview on one logical table row.

- Resuming a session restores `/cost` request counts and saved input/output
  token totals before a new request, including usage covered by compaction.

- Slash-command completion includes discovered project and user commands, with
  descriptions and argument hints. Up/Down selects them; Tab or Enter completes
  a partial name before the existing command expansion for review.

- Settled slash-command output wraps at the terminal width, keeping full
  `/help` descriptions and other command results available in scrollback.

- Completion menus preserve the selected row across terminal resizes and
  ignored keys. Editing the draft still resets the selection for new matches.

- Provider JSON failures preserve redacted provider codes and retry delays in
  structured error detail. `rune ask --json` reports nonempty `error_detail`
  alongside its existing message and stable error code.

- `RuneError` retains typed I/O causes through cloning and contextual file-write
  errors. Generic I/O failures report `io_failure` instead of `transport_failure`;
  filesystem permission denials keep `permission_denied` and their OS cause.

- Cargo and Node package metadata now link to the maintained `AadiXC0DE/Rune`
  repository. The Node package version is aligned with the Rust workspace;
  the documented shared version policy and repository links are checked in CI.

- Offline documentation now maps provider, web, remote MCP, local MCP and shell
  traffic to tested behavior. CLI help and the site describe the same boundary:
  local MCP children and an explicitly permitted unsandboxed shell fallback
  retain network access. Offline mode is not a process-wide network filter.

- Startup budget output labels minimum-of-31 measurements and reports raw
  process latency median and p95 separately from baseline-subtracted work.
  The existing 5 ms version and 8 ms help work budgets remain unchanged.

- `cargo xtask release` writes valid JSON manifests for channels containing
  quotes, backslashes, or control characters, preserving their exact values.

- `cargo xtask budget` and `cargo xtask release` read the freshly built binary
  from `CARGO_TARGET_DIR` when set, including relative paths, instead of using
  a stale binary under `target/release`.

- The Node binding finds `rune.exe` on Windows `PATH`, including when `bin`
  or `RUNE_BIN` names `rune`. Exact names and PATH directory order retain priority.

- The Node binding bounds combined child stdout and stderr to 8 MiB by default,
  configurable with `maxOutputBytes`. Exceeding the cap discards captured output,
  kills the child, and raises `RuneOutputLimitError` with code `OUTPUT_LIMIT`.

- The Node binding validates every required ask-result field, nested token counts
  and tool calls before returning JSON results. A clean exit with an incomplete
  or mistyped result raises `RuneOutputError` naming missing or invalid fields.

- The Node binding rejects nonfinite `timeoutMs` values and delays above
  2,147,483,647 ms before binary lookup or spawning, without timer overflow
  warnings. Positive fractional delays and the maximum timer delay remain valid.

- The Node binding resolves explicit relative `bin` paths against `options.cwd`
  before checking and running the executable. Absolute paths and bare names
  searched on `PATH` keep their existing behavior.

- SDK turns bound unread events to 1,024 entries. A stalled consumer that fills
  the queue cancels cooperative provider and tool work and receives an explicit
  `limit_exceeded` backpressure error with invariant `sdk_event_queue` from
  `Turn::result()`. Event delivery never blocks shutdown, and queued events
  remain readable after the failure.

- SDK prompts with default options honor the agent's configured
  `max_agent_steps` limit. A nonzero `PromptOptions.max_steps` overrides that
  limit for the turn; zero or `off` in the agent limits still allows unlimited
  steps.

- SDK checkpoint creation enforces the same `prompt_history_bytes` cap as
  restoration, returning `too_large` for `checkpoint` instead of bytes that
  cannot be restored under the same limits. The cap includes JSON metadata
  and escaping.

- SDK provider requests retry transient failures using the shared retry policy
  and `provider_max_attempts`, honoring `Retry-After` from the default fetch or
  a host's `post_with_retry_after`. Closing the agent or dropping the turn
  interrupts retry delays. Failed attempts consume no extra agent steps and
  do not enter conversation history or usage totals.

- ACP rejects an entire prompt when any text block has missing or non-string
  `text`, returning `invalid_params` with the malformed block's field path
  instead of silently dropping it.

- ACP cancels active provider and tool work when a protocol frame cannot be
  written or flushed, releases pending permissions, and discards queued prompts.
  Further input cannot start turns after output fails.

- ACP saves model and reasoning effort selections in the session log and
  restores them when loading or resuming, including after reconnecting.
  Older sessions without saved selections use the connection defaults.

- ACP usage updates report the capacity of the model used for that turn after
  a model switch, using the endpoint's model listing and a conservative fallback
  when capacity is unavailable. The default model honors its configured window;
  changes during a turn apply to subsequent turns without affecting other sessions.

- ACP loading and resuming apply the current `additionalDirectories` list
  alongside configured roots, with shared roots kept once. Earlier client roots
  are removed, including when the list is omitted, null, or empty. Invalid lists
  are rejected before replacing the open session.

- ACP session listings sort all matching sessions by most recent activity
  before applying the listing cap, so directory order cannot hide newer sessions.

- ACP session listings include only sessions whose stored workspace matches
  the connection's launch workspace, and report that stored cwd. Sessions with
  no recorded workspace are omitted from listings; direct loading still uses
  the launch workspace as their fallback.

- ACP connects requested stdio MCP servers when creating, loading, or resuming
  a session, advertises their tools to the model, and executes approved calls.
  Servers stay isolated by session and are stopped when no longer in use;
  startup failures and timeouts are reported instead of silently ignored.

- ACP uses the client-supplied session `cwd` for relative file operations,
  workspace instructions and skills, and the cwd reported by session listings.
  The workspace is saved for loading and resuming; an omitted cwd defaults to
  the process's launch workspace.

- Session event reads stay bounded when a log grows after its size check.
  Normal and recovery reads report `too_large` for `event_log` with the
  `log_size` invariant rather than returning a partial log past the size cap.

- Session lock handoffs preserve the new writer's diagnostic record. The
  previous writer clears its record before releasing the lock.

- Session metadata is replaced atomically after durable event appends. Killing
  a writer leaves complete old or new metadata; reopening rebuilds the summary
  from the authoritative event log.
- A metadata refresh failure after an event sync reports the event as durable
  with a repair warning. Recording continues without retrying or duplicating
  the event, and interactive streaming keeps displaying the saved text.

- Setting `parallel_tool_calls = 1` disables parallel tool calls in provider
  requests for Chat Completions, Responses, and Anthropic Messages.

- Provider endpoint validation rejects empty authorities or hosts, control
  characters (including leading or trailing newlines), and embedded whitespace
  before client creation. HTTPS and loopback HTTP endpoints remain accepted.

- Offline provider requests return a nonretryable policy refusal, so generic
  turn hosts report the refusal immediately without backoff or outbound fetches.
  Model listing uses the same refusal, with the `permission_denied` error code.

- Steering submitted during a failed provider attempt or its retry delay is
  included when the next retry request is rebuilt, within the same step.

- Automatic compaction measures the retained tail with instructions, tool schemas,
  and the output reserve before refusing an oversized request. A large removable
  prefix can now be summarized when the retained request fits.

- Tool events and transcript summaries use the registered tool's declared
  activity, so custom Read tools are labelled Reading instead of Running.

- Retained tool results include the truncation marker within the configured
  byte cap, preserving UTF-8 boundaries. Caps smaller than the marker keep
  only the portion of the marker that fits.

- Small tool-result previews returned without retention no longer advertise
  an unreadable handle or a `read_tool_result` instruction.

- Retaining the same tool-result handle again counts its stored bytes once,
  keeping the session's retained-byte total accurate on replacement.

- `grep_files` checks cancellation between buffered chunks within each file,
  including oversized lines. Cancelled searches stop before scanning the rest
  of the file and return a `cancelled` error without partial results.

- `read_file` checks cancellation before file access and between buffered
  chunks while skipping, collecting, or counting lines, including oversized
  lines. Cancelled reads return a `cancelled` error without a partial page.

- Tool validation and execution failures preserve their stable error code,
  message, and diagnostic details, including repair hints, in the model's
  result and saved session output.

- Built-in tools reject unknown arguments in closed schemas on both direct and
  registry calls, naming misspelled fields such as `read_file.start_lien`
  instead of silently using defaults.

- Policy settings writes and updates replace the complete rules file atomically.
  An interrupted write leaves the old rules intact until replacement; backups
  and private file permissions are preserved.

- Settings writers recover automatically after a lock holder is killed. The
  OS releases the lock on process exit; the persistent `.lock` file no longer
  blocks later writers, while live holders retain the two-second wait limit.

- Invalid legacy project limits, such as `max_agent_steps = 10001`, report
  an `invalid_field` diagnostic naming the key and accepted range, matching
  `[limits]` validation while preserving user-selected limits.

- Help for an unknown command, such as `rune help not-real`, exits 1 while
  preserving the diagnostic and hint. Valid command and top-level help exit 0.

- `rune ask --json` prints a failed request's error once on stderr, followed by
  its hint when available, while preserving the JSON failure result on stdout.

- `rune tree --id <id>` shows that exact saved session's branch structure without
  a positional argument, in text or JSON output. The flag takes precedence over
  a positional selector.

- `rune session --id <id>` inspects that exact saved session without a positional
  argument, in text or JSON output. The flag takes precedence over a positional
  inspection selector.

- Declared boolean command flags reject attached values, including empty values.
  `rune sessions --all=no` reports that `--all` takes no value and exits 1.

- Help and the generated command reference describe the accepted aliases
  `login`, `setup`, `provider`, `pr`, `issue`, `cost`, `logout`, and `settings`.
  `logout` behaves like `auth`: without an action it shows connection status;
  `rune auth logout` removes the stored credential.

- `rune help resume` and `rune resume --help` show usage for resuming a saved
  session, and the generated command reference includes `resume`.

- Alt-R reapplies an undone composer edit and restores the draft and caret.

- Ctrl-_ undoes the last composer edit and restores the draft and caret,
  including Unicode grapheme deletions and pasted text.

- Ctrl-Y restores the last text cut with Ctrl-U or Ctrl-K at the caret, leaving
  the caret after the restored text.

- Short terminals describe the usable compact mode instead of saying to resize
  to continue while prompts are still accepted.

- Caught worker panics in unwinding builds display one diagnostic through the
  session renderer without leaving duplicate prompt or status rows. They are
  reported and saved as internal failures rather than user cancellations.

- `grep_files` searches complete source lines, including matches beyond the retained
  one MiB head, with bounded display output. Long-line truncation annotations
  cannot create a match for text absent from the source.
- Unknown `--permission-mode` values fail with `invalid_field`, list the
  accepted modes, and exit 1 instead of silently keeping the configured mode.
- Unknown `--effort` values fail with `invalid_field`, list the accepted
  efforts, and exit 1 instead of silently keeping the configured effort.
- `rune workspace clear --json` reports an empty directory list, matching the
  saved configuration and subsequent `rune workspace list --json` output.
- `cargo xtask gate` checks formatting and Clippy with warnings denied before
  running the size and startup budgets and workspace tests.
- Workspace edits and provider selections honor `RUNE_CONFIG`, preserving
  unrelated settings in that file and leaving the default config untouched.
- `rune ask --json` emits one failure object and exits 1 when the prompt is
  empty or contains only whitespace, including when read from standard input.
- `rune permissions --explain shell:pwd --json` reports one structured decision
  with its outcome, deciding rule and source layer. Positional explanations also
  honor `--json`.
- `rune tree last` shows the branch structure of the most recent saved session
  in the current workspace, including JSON output.
- `rune session last` inspects the most recent saved session in the current
  workspace, including JSON output, instead of parsing `last` as an exact ID.
- `rune auth status` reports the same connection status as `rune auth`, including
  JSON output, and exits successfully.
- `rune usage` honors `--period` when selecting the reporting interval, while
  preserving positional periods and the default 24-hour report.
- CLI sessions automatically compact earlier conversation before sending a model request
  when its estimate reaches `compaction_trigger_percent`, including after tool results. A failed
  summary preserves history and stops the pending request.
- Changing the provider with `--provider` selects its configured model and
  capacity and discards the previous provider's endpoint and credential variable.
  Changing the model with `--model` discards the previous model's capacity;
  overrides naming the same provider or model preserve their settings.
- Changing the model with `RUNE_MODEL` discards the previous model's declared
  context window and reports the default capacity and source. An override naming
  the same model preserves its declared window.
- Changing the provider with `RUNE_PROVIDER` selects its configured model and
  declared capacity, falling back to `models.default`. Without either entry,
  the previous model and capacity are cleared. `RUNE_MODEL` takes precedence.
- Resumed sessions initialize the context meter from saved usage or history
  bytes and label the estimate with its source until the next request.
- README and budget help distinguish the audited 5.44 MiB stripped release
  build for `x86_64-unknown-linux-gnu` from the enforced 8 MiB binary size ceiling.
- Concurrent credential updates and removals hold an OS lock across the full
  update, preserving other provider profiles when multiple processes connect.
- Credential updates and removals replace the complete file atomically, so
  interrupting a writer preserves the previous credentials until replacement.
- Credential updates and removals reject complete serialized files above the
  64 KiB reader cap before writing, preserving the previous readable file.
- Long Unicode tool descriptions truncate at a character boundary, so registering
  a custom tool preserves valid UTF-8 without panicking.
- Completed shell sessions keep their final output until `interact` or `stop`
  reads it, even when another command starts. Completed sessions release their
  running slot, and reading their final output removes the session.
- The shared agent turn loop retains oversized tool output in the live
  conversation and returns a bounded preview with a readable retained handle.
  Both output limits include preview metadata; retained bytes can be retrieved
  through the store API across turns and compaction.
- `rune ask` saves completed exchanges with their prompt, reply, and reported
  usage. JSON reports a resolvable `session_id`; `--no-save` creates no session
  and keeps the identifier empty.
- Failed terminal turns save their visible partial answer and failure cause.
  Resuming retains the answer, and `/tree` shows the failure boundary and code once.
- Cancelled terminal turns save their visible partial answer and a cancellation
  boundary. Resuming retains the answer, and `/tree` shows the boundary once.
- Responses requests now send explicit reasoning effort as `reasoning.effort`.
  Auto keeps provider defaults.
- Chat Completions requests now send explicit reasoning effort as
  `reasoning_effort` to compatible endpoints. Auto keeps provider defaults.
- Anthropic requests now serialize reasoning effort for models that support
  manual extended thinking. Auto keeps provider defaults, None disables thinking,
  and explicit output ceilings bound the thinking budget without being raised.
- Web fetch and search are disabled by default, matching the documented opt-in.
  Set `web_tools = true` or `RUNE_WEB_TOOLS=true` to enable them; offline mode
  still disables both web backends.
- Offline mode disables sandboxed shell networking even when external access
  is granted.
- The user configuration accepts `offline = true` and enforces offline mode
  without discarding the other settings in the file. `RUNE_OFFLINE` still takes
  precedence over the file setting.
- Cancelling a native provider stream releases its socket and reader thread,
  including when the response body stays silent.
- Native provider streams enforce `provider_head_timeout_ms` when response
  headers arrive but the body stays silent, without waiting for the connection
  to close.
- Native provider requests enforce `provider_request_timeout_ms` across the
  response head and streamed body, returning a timeout even while output keeps
  arriving.
- Transcript text wraps to fit narrow terminals, preserving long words and
  their complete endings when finished answers enter scrollback.
- Completion and model menus shrink to fit the terminal height while keeping
  the highlighted choice visible. Closing a menu clears its rows without
  moving the prompt's caret off its row.
- `rune upgrade` verifies a release tar.gz before extracting its single Rune
  executable, so upgrading from a staged release installs a runnable binary.
- Structured questions in terminal sessions now collect choices with the arrow
  keys and Enter, then send the selected answers to the model. Escape or
  Control-C cancels the waiting turn; piped sessions still report input unavailable.
- `rune ask` fails with `unsupported_tool_call` when the provider reports a
  tool-call finish without a completed call.
- File permission rules also match normalized absolute and workspace-relative
  paths, so denying `.env` also denies `./.env` and its absolute workspace path.
- Long drafts scroll horizontally to keep the caret and the text being edited
  visible, both at the prompt and while a turn is running.
- Interactive permission requests display their complete scope and offer Run
  once or Deny. Escape or Control-C cancels the waiting turn without executing
  the request.
- `grep_files` rejects context windows above 1,000 lines with a tool validation
  error, keeping the session usable instead of aborting on an oversized allocation.
- Connecting a provider creates Rune's state directory with mode 0700, so a
  fresh install can start a session with umask 022 or 002.
- Anthropic sessions send the key in the header Anthropic reads.
- Streamed tool calls on the Responses API, reasoning replay, retries of
  errors reported mid-stream, `Retry-After`, unrecognized stop reasons, and
  tool calls ended by a `stop` finish all behave correctly.
- Token usage is summed across the requests of a turn rather than taking the
  largest.
- A paste arrives as text, the terminal is restored after a crash, and the live
  region survives a resize and the bottom row.
- The macOS sandbox lets a command write its temporary directory, so compilers
  and test runners work inside it.
- `/compact` finds a cut when recent prompts took several tool steps.
- A call to a tool that does not exist, or one no rule allows, is answered with
  the reason instead of retried blindly.
- Global flags after the command apply, and `rune connect` hides the key.

## 0.1.15

### Fixed

- The completions for a slash command, and the model picker, are drawn under the
  line being typed. Both were drawn above it, between the input and the answer
  arriving, which is the opposite of where a list opened by typing belongs and of
  what every comparable harness does. An answer growing upward and a list opening
  downward now have their own places, so neither moves the other.
- The list shows six rows at a time with a row saying how far through it is,
  rather than every match: a bare slash matches every command, and drawing all of
  them swallowed the screen.
- Every command in the list is reachable. The arrows were bounded by the number
  of drawn rows rather than the number of matches, so the position row counted as
  a command and everything past the first screenful could not be selected.

## 0.1.14

### Changed

- Web tools received working outbound clients and user-level permission rules,
  so explicitly enabling them could overrule the built-in denial. This release
  enabled web tools by default; 0.1.16 restores the documented opt-in via
  `web_tools = true`. `offline = true` refuses provider requests and disables
  web backends; local MCP processes and unsandboxed commands can still use
  the network.
- The site's canonical and Open Graph URLs name `rune.heyaadi.com`.

## 0.1.13

### Added

- A slash command shows what can be typed next. Typing `/` lists every command
  with the line describing it, typing narrows the list, the arrows move the
  highlight, and tab or enter accepts it. The list comes from the same table the
  help text and the dispatcher use, so a command that is offered is one that
  works.

### Fixed

- The cursor no longer jumps upward. A frame that changed nothing placed the
  cursor by walking to the top of the region first, which only works while the
  caret is on the first row; anywhere else it landed on a status row, so pressing
  down at an empty prompt moved the cursor up.
- An answer is drawn under the question it answers, above the status block, with
  the line being typed pinned underneath. It previously grew downward from the
  input, and because the region is anchored at the bottom of the screen every
  extra row pushed the input upward: the transcript read as question, status bar,
  empty input, then answer, and the input crept up as the reply arrived.

## 0.1.12

### Fixed

- The context window is resolved before the first frame is drawn. The session
  announced itself and corrected the figure once the endpoint answered, so the
  status line showed the compiled default for as long as the lookup took and
  changed under the reader. A number that corrects itself is worse than one
  that arrives late, because while it is on screen it is indistinguishable from
  a right one.

## 0.1.11

### Fixed

- `rune` with no argument starts. Connecting a provider writes the provider and
  the endpoint and no model, and a session then required one before it would
  open a terminal, so the only way in was to pass `--model`. A session now asks
  for the model before its first turn, which is what the picker is for.
- Every model reported a hundred and twenty-eight thousand tokens. The opencode
  endpoint returns an identifier and no capacity at all, and the reader that
  parsed the listing kept only the identifier while discarding any capacity
  beside it. The capacity now comes from the published models.dev catalog, which
  is keyed by the same model identifiers the endpoint lists: `grok-4.7` reports
  five hundred thousand, `kimi-k3` a million and forty-eight thousand, `glm-5.3`
  a million. A figure the endpoint states is kept, because the endpoint
  describing its own model is the better authority.
- The catalog is cached under the state root, so a session pays the download
  once, and an offline run still knows the window of the model it is talking to.

## 0.1.10

### Fixed

- The interface no longer writes over itself. When the live region grew taller
  than the space below the cursor, the rows that were gone were erased a row at
  a time with a newline, and a newline at the bottom of the screen scrolls: the
  rows just written were pushed off the top. Nothing capped the region to the
  terminal either, so a long answer could be taller than the screen. The status
  block was drawn a second time from the previous frame and the answer was
  written over in the middle. Erasing is now one erase-to-end-of-screen, which
  never moves the cursor, and the renderer is told the terminal height so the
  region it draws is one it can also repaint.
- The context meter reads the model's real window. The session never asked the
  endpoint what the selected model serves, and the reader that parses an
  endpoint listing kept only each model's identifier while discarding the
  capacity beside it. A model serving a million tokens was budgeted against a
  compiled default of 128k and reported as nearly full before anything had been
  said. The listing now keeps the capacity under any of its usual names, and a
  window declared in the configuration still wins over the endpoint's figure.

### Added

- `rune` with no argument starts a session on a fresh install. There is no
  provider yet, so the connection flow runs first and the session starts on what
  it chose. A piped or machine invocation is still not asked anything.
- `/models` is accepted as a spelling of `/model`. `/model` with no argument
  opens the picker, and choosing a model adopts that model's own window.

## 0.1.9

### Added

- Choose a model from inside a session with `/model`. It lists what the endpoint
  serves, narrows as you type, and is driven with the up and down arrows. The
  choice applies to the next turn and is written to the configuration, so the
  next session starts on it. Naming one directly, `/model <id>`, still works.
- `/status` reports the model, provider, endpoint, permission mode, effort,
  session, workspace, and how much of the context window is in use. `/cost`
  reports what this session has spent.
- `/compact` summarizes older turns to free the context window, `/undo` puts
  back the files the session changed, `/copy` puts the last reply on the
  clipboard, `/new` starts a fresh conversation, `/rename` titles the session,
  and `/tree` shows the turns it holds.
- The up and down arrows recall earlier prompts and move a selection. Neither key
  did anything before: the line editor had a history walk that nothing called.

### Fixed

- Command output is drawn where it belongs. Every command wrote straight to the
  terminal, which put its output at the cursor position inside the region the
  renderer repaints, so the next frame drew over it and the screen showed a
  mixture of the two. Output is now committed through the renderer like any
  other finished text.

## 0.1.8

### Added

- The web tools work. Both were registered with a backend that refused every
  request and were then denied by a built-in rule that nothing could override,
  so `web_search` and `web_fetch` failed whatever the user asked for. They now
  reach the network through the one module that is allowed to, and
  `web_tools = true` enables them.

### Fixed

- A finished tool call shows one line in the conversation instead of its whole
  result. Reading a four-hundred-line file used to print all four hundred lines
  into the chat, burying the answer under the material it was drawn from. The
  result still reaches the model and the session log in full.

## 0.1.7

### Added

- A model can declare its context window in the configuration, as either a bare
  identifier or a table naming the window. `rune config` reports which is in
  force and where it came from. A model with a larger window used to be budgeted
  against a compiled default of 128k, so a million-token model showed as nearly
  a fifth full before anything was said.

### Fixed

- The context meter no longer overstates what has been used. It summed the input
  count of every turn, but each turn resends the whole conversation, so the same
  history was counted once per turn and a session appeared to fill its window
  several times over. It reports the size of the conversation now.
- Streaming no longer stutters. Every delta re-wrapped the entire answer and
  rewrote every row of the live region, which is quadratic in the length of the
  response: a three-thousand character answer wrote six hundred and eighty
  thousand bytes to the terminal. Only what changed is written, which brings the
  same answer to sixty-four thousand bytes, and wrapping is done once per line
  rather than once per delta.

## 0.1.6

### Added

- Reasoning streams in its own lane, indented and in a secondary colour, above
  the answer. It used to disappear the moment a turn ended, because it was shown
  while arriving and then dropped rather than kept.

### Fixed

- The cursor no longer overlaps the status line. After a prompt was submitted the
  frame carried no input row, so the cursor fell back to the last row of the
  region, which is a status row, and stayed there until streaming happened to
  supply a row of its own. Every frame now draws the input row.

## 0.1.5

### Added

- Responses stream. Text appears as the model produces it rather than after the
  whole answer has arrived, so a long reply starts showing immediately.

### Fixed

- The status line sits above the input, where a reader looks for it and where it
  does not move while an answer arrives. The answer grows downward from the
  input, so a long reply never pushes the line being typed off the screen.
- A protocol client no longer receives the answer twice. The server sent the
  finished text as one chunk because there was nothing to stream; with the
  deltas arriving as they are produced, sending the whole answer again
  duplicated what the client had already seen.

## 0.1.4

### Added

- Text wraps between words instead of at the column, so model output no longer
  breaks a word in half. A single word longer than the line is still split,
  because the alternative is overflowing the terminal.

## 0.1.3

### Fixed

- The interactive screen no longer garbles. Two components were writing to the
  terminal: finished text was printed in the flow while the live region was
  drawn at absolute rows, so the printed text moved the rows the region was
  placed at and characters were overwritten. There is now one writer.
- The width comes from the terminal rather than a fixed 100 columns, so a line
  no longer wraps onto a row the renderer did not count. The transcript wraps at
  the width the reader actually has instead of mid-word at 80.
- The cursor is visible where it is typing. The line being edited is drawn by the
  program with the cursor placed inside it, rather than relying on the
  terminal's echo, and the line is committed to the screen when it is submitted
  instead of being erased with the region it was typed in.

### Added

- The prompt is a full line editor: cursor movement by character and by word,
  home and end, delete by character and by word, kill to either end, and paste.

## 0.1.2

### Added

- `rune models` lists the models the configured endpoint serves, read from the
  endpoint itself. A model released after this build appears, which a compiled
  table cannot offer. `rune models --offline` reports the configured model alone.
- Interactive session with a prompt, slash commands, and a status line showing
  the model, the permission mode, and the context left.

### Fixed

- A turn that called several tools at once sent only the first result back, so
  the conversation had two calls and one answer. The endpoint refuses that, and
  since it says so in an empty body the failure was reported as a bare status
  with nothing to act on. Every tool result now reaches the endpoint, the
  provider's own explanation appears in the error, and a rule written as `*`
  matches a tool that takes a glob, which it previously did not.
- An interactive session ran with no permission rules, so every action fell to
  the mode default. In automatic mode that refused every tool call rather than
  allowing the reads and in-workspace edits a fresh install is meant to permit.

### Added

- `rune ask` for one bounded turn, with a JSON result object.
- Session persistence: every turn is written to a log, sessions can be listed,
  inspected, resumed, paged, and shown as a branch tree.
- Recovery of a damaged session into a new one, and a report of the log schema
  a session was written with.
- Permission rules with a specificity comparison, an explanation for a single
  action, and automatic review of unresolved actions in auto mode.
- Sandboxed command execution on macOS and Linux, reported by `rune doctor`.
- Workspace trust: a repository can declare servers and directories, and none of
  them apply until approved, with approval recorded against the canonical path.
- Tools: file read, glob, grep, write, edit, shell with supervised sessions,
  web fetch, web search, image analysis, skill loading, skill search, skill
  install, structured questions, and subagent delegation.
- User-defined slash commands loaded from the workspace and the configuration
  directory, expanded into the composer rather than submitted.
- Prompt history with recall scoped by workspace or session, and a session title
  derived from the opening prompt.
- Skills with a name and a description advertised in the prompt, whose full
  instructions load only when asked for.
- A theme, a status footer, a scrolling transcript screen, and a composer that
  edits by character and by word.
- `rune upgrade` and `rune uninstall`, which verify an artifact against a
  checksum before replacing anything.
- Offline mode, which refuses provider requests and disables web backends.
- A generated command reference at `COMMANDS.md`.

### Changed

- An error message no longer repeats its own remedy; the hint is printed on its
  own line.
- A limit switched off with `off` now applies from a configuration file.
- A session listing is scoped to the workspace it ran in unless `--all` is given.

### Fixed

- Offline mode was parsed and never enforced, so a run that asked to stay
  offline still made provider requests.
- The system prompt override was checked for but never read, so writing one had
  no effect.
- A prompt whose skill catalog was cut was never told anything was omitted.
- A sandboxed command could not write in its own workspace when no working
  directory was given.
- A tool result was retained across a turn without a bound on the total.

## 0.1.1

### Added

- `rune connect` with no argument lists the providers, takes a choice, and asks
  for what that provider needs, so a first connection needs nothing looked up.
- OpenCode is available in both of its tiers, as `opencode` and `opencode-go`.
  They share a key and differ in endpoint; the subscription requires the header
  that names its conversation.

### Fixed

- A provider connected by name could not be read back, so a self-hosted endpoint
  appeared to connect and then had no effect.
- Connecting a second provider reused the first one's endpoint, sending requests
  to a host the user never named.
- The published download is compressed. It was named `.tar.gz` and contained an
  uncompressed tar, which `tar` opened by sniffing the format while other
  readers refused it.
- Session identifiers are generated through the same randomness crate the TLS
  stack uses, removing the second copy from the binary.
