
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
<hc mail="m42" from="owner" thread="th7" reply="hc mail reply m42" forward="hc mail send AGENT TEXT --in m42">Is the release ready?</hc>
```

- Answer with exactly the command it names, so the answer lands in the same
  conversation: `hc mail reply m42 "Yes: tagged v1.4, CI green."` Never answer
  the owner with a new `hc mail send owner`: it is refused while the owner
  waits for your answer (`unanswered`), because that answer would land in a
  new conversation.
- Mail that needs no answer: `hc mail ack m42`. A reply also counts as read.
- To pass it on, use the `forward` command it names, with the agent and your
  text: `hc mail send reviewer "Check y.rs" --in m42`. Passing on your own
  message counts as reading it, but its answer is still yours to send, with
  `hc mail reply m42` once the help is back: until then it still counts as
  waiting for your answer (`unanswered`, `reply` without an id). The help
  that comes back is for m42, not a question to you.
- `again="2"`: the same message once more, because your program restarted
  (or the agent in your terminal ended and you began, even inside a loop like
  `while :; do claude; done`, with or without job control) before it was read.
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
got>` (the `forward` the message names): its answer comes back to you in that
same conversation, and you answer the original with `hc mail reply <it>`.

States: `queued` (kept, not typed yet; `why` says what it waits for),
`delivering`, `delivered` (typed into the recipient; the owner's arrive at
once), `read` (acked, or passed on with `send --in` by its recipient), `answered`, `bounced` (the recipient's terminal
finished or was removed: it went nowhere else, and the sender gets a notice). Mail is
typed only into the agent that reports status, while that very process is
in front (not its shell, not a wrapper's `sleep` between two runs) and it is
not blocked, after a person's unsent draft, like `hc send`; a shell
never gets it. `reply` without an id, and the guard on `send owner`, count
only mail already typed into you (or passed on) and neither answered nor acked. Mail survives
core restarts and crashes; `attempts` counts how often it was typed. A planned
restart (`hc server restart`) first finishes the message it is typing, its
Enter too: only a crash can leave one half typed, to be typed `again`.

## Known limits

- Who reads the terminal tells one agent from the next: the foreground
  process group, and in it the oldest process other than its leader whose
  input is the terminal (an agent under a wrapper without job control), else
  its leader. A program the agent itself runs on the terminal (an editor it
  opens) counts as the agent while it runs: mail waits for it to close, and
  mail typed before it is typed `again` if the agent reported status while it
  was open.
- Who reported status last (the process, with when it started, so a pid
  used again is not taken for it) is saved as soon as it changes and kept
  across core restarts and crashes. If that agent is gone when a core starts,
  mail waits for the next report rather than guess: whoever reads the
  terminal then may be a wrapper's `sleep`. A crash in the instant between a
  new agent's first report and that save leaves mail waiting for the agent's
  next report.
- An agent that last reported to a core older than this one is unknown: the
  first core of this version takes whoever reads the terminal when it first
  looks. If its agent had just died with a stale status and a wrapper's
  `sleep` reads the terminal then, mail can be typed into that `sleep`
  (`delivered`, never read). Its next report sets it right.
- Windows has no process groups to look into: an agent that ends and another
  that starts under the same shell look like one, so mail is not typed again.
- An agent that decides at its start that the terminal takes no status
  reports never reports, so it has no mailbox (`not_an_agent`): start it
  again. Claude Code (2.1.332) asks with `OSC 7501 ; ?` and settles on "no"
  if its own event loop has not read the answer within 2 s, as in a start
  stalled that long. The core answers as it reads the question.
