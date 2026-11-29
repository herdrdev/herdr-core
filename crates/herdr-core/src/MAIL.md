
# Mail: messages that wait, and answers that find their conversation

`qc send` types text into a terminal and forgets it. `qc mail` keeps each
message on disk until it is read, types it into the agent when it can take
it, types it again into the agent's next program if it restarted before
reading, and sends every answer back to the conversation the question came
from. Mail stays on this machine.

Who you are: inside an agent's terminal (one that reports status), that
terminal (`t7`). Anywhere else (a person's shell, a script, the app) you are
`owner`, the person.

## When mail arrives

It comes as your input, tagged:

```text
<qc mail="m42" from="owner" thread="th7" reply="qc mail reply m42">Is the release ready?</qc>
```

- Answer with exactly the command it names, so the answer lands in the same
  conversation: `qc mail reply m42 "Yes: tagged v1.4, CI green."` Never answer
  the owner with a new `qc mail send owner`: it is refused while the owner
  waits for your answer (`unanswered`), because that answer would land in a
  new conversation.
- Mail that needs no answer: `qc mail ack m42`. A reply also counts as read.
- `again="2"`: the same message once more, because your program restarted
  before it was read. If you already handled `m42`, don't do it twice: answer
  or ack it. A second `qc mail reply m42` returns your first answer
  (`duplicate: true`) and sends nothing; `--again` sends another.
- `from="mail"`: a notice from the core (a message of yours bounced). Ack it.
- `re="m40"`: this message answers your `m40`.

Write long text to a file and send its path (at most 16 KiB per message).

## Send, delegate, list

```sh
qc mail send t7 "Review src/x.rs"                 # a new conversation (th8)
qc mail send reviewer "Same for y.rs" --in m42    # inside m42's conversation
qc mail send owner "Deploy finished" --new        # a new one while you owe an answer
qc mail ls                                        # your mail, with states
qc mail ls --mailbox owner                        # the owner's mailbox
qc mail ls --thread th7                           # one conversation
qc mail ls --label card=12 --all                  # the conversation a card points to
qc mail label th7 card=12                         # mark a conversation (card= removes)
```

When you pass a question on to another agent, use `--in <the message you
got>`: its answer comes back to you in that same conversation, and you answer
the original with `qc mail reply <it>`.

States: `queued` (kept, not typed yet; `why` says what it waits for),
`delivering`, `delivered` (typed into the recipient; the owner's arrive at
once), `read`, `answered`, `bounced` (the recipient's terminal finished or
was removed: it went nowhere else, and the sender gets a notice). Mail is
typed only into a program that reports status and is not blocked, after a
person's unsent draft, like `qc send`; a shell never gets it. Mail survives
core restarts and crashes; `attempts` counts how often it was typed.
