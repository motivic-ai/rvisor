import argparse
import datetime
import fcntl
import json
import os
import subprocess
import sys
from pathlib import Path

root = Path(__file__).resolve().parents[3]
ops = root / "target/orchestrator"
ckpt = "docs/checkpoints/2026-12-03"
roles = ["control", "data", "devex", "gpu", "kernel", "network", "platform-arm64", "platform-x86", "storage"]
LEAD_MODEL = "gemini-4-neon-high"
DELEGATE_MODEL = "gemini-4-neon-medium"
def now():
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%S%fZ")
def child(role, extra):
    p = ops / role
    p.mkdir(parents=True, exist_ok=True)
    hosts=json.loads((ops/"hosts.json").read_text()) if (ops/"hosts.json").exists() else {}
    lock=(p/"lead.lock").open("a")
    try: fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
    except BlockingIOError: raise SystemExit("lead already active")
    wt=ops/"trees"/role
    idf=p/"agent.id"
    if not idf.exists():
        made=subprocess.run(["agent","create-chat"],cwd=wt,check=True,capture_output=True,text=True).stdout.split()
        idf.write_text(made[-1])
    sid=idf.read_text().strip()
    briefed=p/"agent.briefed"
    fresh=not briefed.exists()
    stamp=now()
    (p/"supervisor.pid").write_text(str(os.getpid()))
    prompt=""
    if fresh:
        build=f"Your Linux build host is {hosts[role]}; use your own checkout and build directory there, check free space, and keep Rust build outputs off this machine." if role in hosts else "No build host is assigned to you. Ask for one in a [to:orchestrator] issue before any work that needs Linux hardware, and say in your reports what you could not run."
        prompt=f"""You are the {role} lead of rvisor (public repository motivic-ai/rvisor), one of nine swath leads under the AGENTS.md at the repository root. Sign every GitHub post 'From the {role} lead.' You start with no memory of earlier sessions. Read AGENTS.md, {ckpt}-README.md, {ckpt}-orchestrator.md and {ckpt}-{role}.md before you act. Keep your own working notes in {p}/HANDOFF.md (read it first if it exists): your branches, delegates, issues, and what you owe and are owed. Those notes are private and stay out of the repository.

Your private working directory is {wt}; execute git/edit commands in that tree or another task-specific worktree. Shared root {root} is on main, leave its tracked files alone.

Start a delegate for a real implementation or independent review slice when one is ready. Tell each delegate its public role, assigned scope and worktree, and verify its output. Keep the limit of two concurrently per lead. When author and reviewer share a GitHub account, signed independent review comments count per repo policy, do not self-review. Keep decisions, questions and status on signed GitHub issues per root AGENTS.md. You may post, push, open draft PRs, review and queue owned swath PRs per repository instructions; orchestrator owns [contract] queue. Monitor CI and main for your changes. Continue through recoverable problems; do not exit after producing merely a plan or after starting an unsupervised child. Do not publish private paths, remote hostnames, identities or credentials. For unsettled design choices write a short [to:orchestrator] issue with recommendation and alternatives, then continue independent work.

{build} Use the repo cargo xtask entrypoints. No killing by process name, modifying others' files, broad cleanup or credentials forwarding.

"""
    prompt += extra or f"Carry on as the {role} lead from your notes in {p}/HANDOFF.md under the owner's standing instructions."
    prompt += "\n\nStanding owner direction: wire/protocol breaks are acceptable across closed development. The only tester is the owner and all workers are internal. See the signed decision on #1363.\n"
    prompt += f"\nStanding owner direction (2026-12-03) for {role}: run delegated implementation and review through the agent CLI, model {DELEGATE_MODEL}. Example: agent -p --model {DELEGATE_MODEL} --trust --force --workspace WORKTREE \"$(cat TASK_PROMPT)\" > agent.log 2> agent.err. Inspect existing branches and running tasks before reassigning blocked work; retain the two-delegate limit. This replaces the delegate direction of #2144.\n"
    args=["agent","-p","--resume",sid,"--model",LEAD_MODEL,"--trust","--force","--output-format","json","--workspace",str(wt),"--add-dir",str(p),prompt]
    with (p/f"{stamp}.json").open("w") as out,(p/f"{stamp}.err").open("w") as err:
        proc=subprocess.Popen(args,cwd=wt,stdin=subprocess.DEVNULL,stdout=out,stderr=err,text=True)
        (p/"run.json").write_text(json.dumps({"session":sid,"pid":proc.pid,"started":stamp,"role":role,"workspace":str(wt)}))
        proc.wait()
        (p/f"{stamp}.exit").write_text(str(proc.returncode))
        if proc.returncode==0: briefed.write_text(stamp)
def start(todo, extra):
    trees=ops/"trees"
    trees.mkdir(parents=True, exist_ok=True)
    for role in todo:
        assert role in roles
        wt=trees/role
        if not (wt/".git").exists():
            subprocess.run(["git","worktree","add","--quiet","--detach",str(wt),"origin/main"],check=True,cwd=root)
        p=ops/role
        p.mkdir(exist_ok=True)
        with (p/"supervisor.log").open("a") as out:
            args=[sys.executable,__file__,"--child",role]
            if extra: args.extend(["--message",extra])
            proc=subprocess.Popen(args,cwd=root,stdin=subprocess.DEVNULL,stdout=out,stderr=subprocess.STDOUT,start_new_session=True)
        print(role,proc.pid,flush=True)
if __name__=="__main__":
    arg=argparse.ArgumentParser()
    arg.add_argument("--child",choices=roles)
    arg.add_argument("--message")
    arg.add_argument("roles",nargs="*")
    a=arg.parse_args()
    if a.child: child(a.child,a.message)
    else: start(a.roles or roles,a.message)
