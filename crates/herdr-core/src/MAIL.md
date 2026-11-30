
# Mail: messages that wait, and answers that find their conversation

`hc send` types text into a terminal and forgets it. `hc mail` keeps each
message on disk until it is read, types it into the agent when it can take
it, types it again into the agent's next program if it restarted before
reading, and sends every answer back to the conversation the question came
from. Mail stays on this machine.

Who you are: inside a terminal, that terminal's agent (`t7`), and only while
an agent reports status there: a plain shell in a terminal has no mailbox and
is refused (`not_an_agent`). Outside every terminal (a person's own shell, a
script, the app) you are `owner`, the person. `hc mail ls --mailbox owner`
reads the owner's mailbox from anywhere.

## When mail arrives

It comes as your input, tagged:

```text
<hc mail="m42" from="owner" thread="th7" reply="hc mail reply m42">Is the release ready?</hc>
```

- Answer with exactly the command it names, so the answer lands in the same
  conversation: `hc mail reply m42 "Yes: tagged v1.4, CI green."` Never answer
  the owner with a new `hc mail send owner`: it is refused while the owner
  waits for your answer (`unanswered`), because that answer would land in a
  new conversation.
- Mail that needs no answer: `hc mail ack m42`. A reply also counts as read.
- `again="2"`: the same message once more, because your program restarted
  (or the agent in your terminal ended and you began, even inside a loop like
  `while :; do claude; done`) before it was read.
  If you already handled `m42`, don't do it twice: answer or ack it. A second `hc mail reply m42` returns your first answer
  (`duplicate: true`) and sends nothing; `--again` sends another.
- `from="mail"`: a notice from the core (a message of yours bounced). Ack it.
- `re="m40"`: this message answers your `m40`.

Long answers: `hc mail reply m42 < answer.txt` (an id alone reads the answer
from what is piped in). Write longer text to a file and send its path (at
most 16 KiB per message). Control characters are dropped from messages.

## Send, delegate, list

```sh
hc mail send t7 "Review src/x.rs"                 # a new conversation (th8)
hc mail send reviewer "Same for y.rs" --in m42    # inside m42's conversation
hc mail send owner "Deploy finished" --new        # a new one while you owe an answer
hc mail ls                                        # your mail, with states
hc mail ls --mailbox owner                        # the owner's mailbox
hc mail ls --thread th7                           # one conversation
hc mail ls --label card=12 --all                  # the conversation a card points to
hc mail label th7 card=12                         # mark a conversation (card= removes)
```

When you pass a question on to another agent, use `--in <the message you
got>`: its answer comes back to you in that same conversation, and you answer
the original with `hc mail reply <it>`.

States: `queued` (kept, not typed yet; `why` says what it waits for),
`delivering`, `delivered` (typed into the recipient; the owner's arrive at
once), `read` (acked), `answered`, `bounced` (the recipient's terminal
finished or was removed: it went nowhere else, and the sender gets a notice). Mail is
typed only into the agent that reports status, while that very process is
in front (not its shell, not a wrapper's `sleep` between two runs) and it is
not blocked, after a person's unsent draft, like `hc send`; a shell
never gets it. `reply` without an id, and the guard on `send owner`, count
only mail already typed into you and neither answered nor acked. Mail survives
core restarts and crashes; `attempts` counts how often it was typed.

## Known limits

- An agent that exits right after it reports its status, without reporting
  `state=clear` first, leaves that status behind. In a wrapper's pause (the
  `sleep` in `while :; do agent; sleep 5; done`, run by `sh -c` without job
  control, so `sleep` is in the agent's own process group) the core can't
  tell that the agent left: mail is typed into `sleep`'s tty and shows
  `delivered`, though no agent read it. Report `state=clear` before exiting.
  Claude Code does (checked with 2.1.332: after `/exit` its status is gone
  while the wrapper's `sleep` runs; a program that reports and exits without
  it keeps its status there), so it isn't affected.
