# Local runtime acceptance

These macOS-only checks execute real Rupu workers against disposable storage. Supply an explicit built executable and a fresh alphanumeric evidence name. They never load the normal Rupu account store, connect to an existing CP, or call an external model. No hosted CI is needed.

```sh
python3 tools/acceptance/cancel_command.py --runtime /absolute/path/to/rupu --name command-check
python3 tools/acceptance/controlled_session.py --runtime /absolute/path/to/rupu --name session-check
python3 tools/acceptance/controlled_population.py --runtime /absolute/path/to/rupu --name population-pilot --units 3
python3 tools/acceptance/controlled_messages.py --runtime /absolute/path/to/rupu --name directed-messages
```

Each creates a private directory beneath `/private/tmp`, captures the exact executable SHA-256, and writes `result.json`. Existing evidence directories are never reused. The generated bearer token stays in a private file and is not printed. The sandbox denies external network access and access to the user's normal Rupu account store. Environment inheritance is restricted; the local model uses a literal fixture key.

`cancel_command.py` executes a bounded sleep workflow, observes the actual descendant process, cancels through the CP API, checks that the descendant stops, and restarts only its own CP to verify persisted cancellation. It qualifies workflow command cancellation, not inference Stop.

`controlled_session.py` drives a loopback OpenAI-compatible streamed model. It verifies SSE reconnection, stale-run cancellation refusal, provider disconnect on Stop, actual Bash descendant cleanup, paired interruption results, preserved earlier side effects, prevention of later tool/provider dispatch, abrupt worker death, and explicit session recovery. `--pilot-only` limits the check to normal streaming/reconnection and CP restart. `--normal-command-only` isolates normal completion with a redirected, untracked background child; the foreground command must complete successfully without leaving that child executing. This does not test or stop separately admitted managed background jobs. Full checks require the exact-session cancellation and command-supervisor implementation. A passing source build alone does not establish these outcomes.

`controlled_population.py` executes an actual agent workflow with concurrency two and verifies one successful engine transcript and controlled provider request per unit. Start with three units. `--units 1000` is bounded to ten minutes and should run only after a successful pilot and with available CPU capacity. `--hold` keeps its own loopback CP available for read-only native paging/navigation inspection, until its stop sentinel or two-hour ceiling. A private receipt contains the endpoint, token-file path, and sentinel. These are real engine agent records with deterministic local responses; they are not an external-provider or substantive security review qualification.

The scripts send no existing project source. They may leave their evidence directories for inspection. Private credentials from another connection must never be substituted. Runtime tests qualify the executable whose hash appears in each receipt; they do not prove that an installed app embeds that executable.

`controlled_messages.py` starts two real parallel workflow agents with only `msg.send` and `board.read`. It sends an operator message to the exact live recipient, rejects a stale recipient run, then lets the sender execute its typed message tool. Both messages must appear in the receiver's next actual model request and have seen receipts. The agent message must be Sent in the sender transcript and Received in the receiver transcript; the operator message must be Received in the receiver transcript. Four controlled model calls are expected. `--hold` retains its isolated CP for native inspection for at most two hours. Use an immutable helper copy if another process may rebuild the candidate path.

`controlled_delegate.py --runtime /absolute/path/to/rupu --name delegate-stop` exercises two real sessions, each awaiting a tool-free child. Stop must end only the selected wait, retain the actual child handle and unconfirmed cleanup receipt, close that child's controlled provider request, and preserve the warm parent worker. The second session must remain active until separately stopped. A subsequent turn in the first session must use the same worker without replaying either stopped child. This check requires the cancellation-aware join and explicit stopped-parent implementation; it is intentionally distinct from full managed runtime drain.
