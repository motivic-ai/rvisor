# Lead launcher

From the acting orchestrator. `leads.py` starts one long-running agent session per swath lead and resumes it later. This is the launcher the 1–3 December stretch used, changed for the owner's direction for the next machine: leads run as `gemini-4-neon-high` and their delegates (implementers, reviewers) as `gemini-4-neon-medium`, both through the `agent` command-line tool.

**Not yet run for real.** This version was exercised against a stub of `agent` only: flags, chat reuse, the briefing, the per-role lock. No model turn has gone through it. Start one lead, read its output, then start the others.

## Needs

- This repository cloned, with `origin` fetched.
- `agent` installed and logged in. Probe: `agent -p --model gemini-4-neon-medium --trust 'Reply with the single word OK and stop.'`
- `gh` and `git` able to push branches and comment on this repository.
- Optional: `target/orchestrator/hosts.json`, a map from role to an ssh destination for that lead's Linux build host. Without it a lead is told it has none.

## Use

From the repository root:

```sh
L=docs/checkpoints/2026-12-03-launcher
python3 $L/leads.py --message "$(sed s/ROLE/kernel/g $L/resume-message.txt)" kernel
python3 $L/leads.py kernel            # later: carry on from its own notes
python3 $L/leads.py                   # all nine
python3 $L/delegates.py               # delegates running now, by swath
```

What it does for a role:

- Creates a worktree at `target/orchestrator/trees/<role>` (detached at `origin/main`) if there is none. `target/` is ignored by git.
- Creates a chat with `agent create-chat`, keeps its id in `target/orchestrator/<role>/agent.id`, and resumes that chat on every later start.
- Until a turn of that lead has ended with exit code 0, puts a briefing in front of the message: the role, the rules, and where to read (`AGENTS.md`, this checkpoint).
- Appends the owner's standing directions, including how to start a delegate.
- Writes `run.json` (process id, chat id, start time), and per turn `<stamp>.json` (output), `<stamp>.err` and `<stamp>.exit`, in `target/orchestrator/<role>/`. One turn at a time per role (`lead.lock`).

To reach a lead that is running: send SIGTERM to the process id in its `run.json` (check its command line first), wait for the `.exit` file, then start it again with `--message`. Messages sent any other way did not reach headless sessions in the last stretch.

Each lead keeps its own notes in `target/orchestrator/<role>/HANDOFF.md`. They are private working notes and stay out of the repository.
