# Known issues

Places where Orrery works, but less well than it should: slow, wasteful, or awkward. Some come
from Moonraker, kept on purpose so clients see the same thing; others are Orrery's own. Each
entry says what you see, why it happens, and what a fix would take.

Something Moonraker does that Orrery doesn't, or does worse, is a regression and goes in
[regressions.md](regressions.md) instead. An Orrery feature that stopped working is a bug to
fix, not an entry here.

## Entry format

```markdown
### <id>: <short title>

- **Area:** the component
- **What you see:** the behaviour, as a user meets it
- **Why:** what causes it: Moonraker and its clients, or Orrery's own choice
- **Fix:** what a fix would take, and the catch
```

## Entries

### agent-start-wait: a call to an agent that isn't there waits up to 10 seconds

- **Area:** agents
- **What you see:** a call to a configured agent that hasn't connected, or hasn't registered the
  method it calls, takes up to 10 seconds to answer "Agent <name> not connected", or that the
  method doesn't exist. A method the agent never registers waits out the whole window. Moonraker,
  with Spoolman and the update manager built in, answers at once. Orrery's own tests wait too, so
  `crates/orrery/tests/agents.rs` takes about 20 seconds.
- **Why:** a client that calls while Orrery or the agent is still starting gets its answer, not
  an error. The wait counts from the call, or from when the agent connected, whichever ends
  first (`AGENT_START_WAIT` in `crates/orrery/src/server.rs`).
- **Fix:** to be made better later, for clients and for the tests (user, 2026-11-29). Orrery
  could stop waiting once an agent has registered its endpoints, but it can't tell when an
  agent is done.

### queue-reorder-times: reordering the job queue resets every job's time

- **Area:** job queue
- **What you see:** after you drag jobs into a new order in Fluidd, every job in the queue shows
  the same "time added": the time of the move.
- **Why:** the queue has no request to move a job, apart from `jump`, which moves one job to the
  front. Fluidd reorders by sending the whole list again with `reset: true`
  (`src/components/widgets/job-queue/JobQueueBrowser.vue`). Moonraker then clears the queue and
  creates each job again, with a new `job_id` and the current time.
- **Fix:** when a reset list names a file that was already queued, reuse that job and
  its time. When the same file is queued more than once, Orrery can only guess which time goes
  with which copy. The fix would be a difference from Moonraker, described in
  `comparison.md`.
