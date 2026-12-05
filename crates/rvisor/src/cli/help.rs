pub(crate) fn print_root_help() {
    println!(
        "rvisor — CLI, local stack launcher, and dashboard proxy\n\
         \n\
         USAGE:\n\
         \x20 rvisor [GLOBAL OPTIONS] <COMMAND> [ARGS...]\n\
         \n\
         GLOBAL OPTIONS:\n\
         \x20 --url <URL>                  API URL (env: RVISOR_API_URL or RVISOR_RPC_URL)\n\
         \x20 --internal-url <URL>         Internal API URL (env: RVISOR_INTERNAL_URL)\n\
         \x20 --api-key <KEY>              API bearer token (env: RVISOR_API_KEY or RVISOR_API_KEY_FILE)\n\
         \x20 --request-timeout <DUR>      HTTP request timeout (e.g. 30s, 500ms, 5m)\n\
         \x20 --json                       Emit machine-readable JSON\n\
         \x20 -V, --version                Print CLI version\n\
         \x20 -h, --help                   Show this help\n\
         \n\
         RESOURCES (<noun> <verb>):\n\
         \x20 sandbox    Manage sandboxes (create|ls|get|wait|rm|clone|resume|fork|exec|shell|attach|logs|snapshot)\n\
         \x20 fs         Direct sandbox filesystem (stat|ls|mkdir|rm|mv|read|write|watch)\n\
         \x20 snapshot   Manage snapshots (create|rm)\n\
         \x20 tunnel     Manage port tunnels (create|ls|rm|rotate)\n\
         \x20 function   Manage serverless function pools (create|ls|get|update|status|rollback|retire|rm)\n\
         \x20 group      Manage gang-scheduled job groups (create|get|ls|delete)\n\
         \x20 workflow   Manage durable workflows and runs (create|ls|get|update|rm|run|runs|run-get|cancel|step)\n\
         \x20 cron       Manage cron triggers (create|ls|get|update|rm)\n\
         \x20 domain     Manage custom ingress domains (create|get|verify|revoke)\n\
         \x20 token      Manage service bearer tokens (create|ls|rm)\n\
         \x20 image      Manage container images\n\
         \x20 build      Manage image builds\n\
         \x20 volume     Manage persistent volumes\n\
         \x20 secret     Manage encrypted secrets (set|get|ls|delete)\n\
         \x20 billing    Inspect tenant usage and debit ledger (usage|ledger)\n\
         \x20 local      Local dev stack and dashboard (up|smoke|dashboard)\n\
         \x20 worker     Worker host commands (join)\n\
         \x20 admin      Operator and fleet commands (workers|release|control-plane|fleet|tenant|ingress|machines|quotas|alias)\n\
         \n\
         SHORTCUTS:\n\
         \x20 deploy     Deploy an application\n\
         \x20 run        Create and run a sandbox\n\
         \x20 serve      Run an application locally\n\
         \x20 ps         List sandboxes (alias for `rvisor sandbox ls`)\n\
         \x20 shell      Open an interactive shell in a sandbox\n\
         \x20 exec       Run a command in a running sandbox\n\
         \x20 logs       Fetch output from a sandbox\n\
         \x20 forward    Expose or forward a sandbox port\n\
         \x20 login      Configure API credentials\n\
         \x20 logout     Clear stored API credentials\n\
         \x20 whoami     Show active API endpoint and auth status\n\
         \x20 health     Check control-plane health (`GET /healthz`)\n\
         \x20 version    Print CLI and optional server version\n\
         \n\
         Run `rvisor <command> --help` for subcommand details."
    );
}

pub(crate) fn print_subcommand_help(cmd: &str) {
    match cmd {
        "sandbox" => println!(
            "USAGE:\n\
             \x20 rvisor sandbox <VERB> [ARGS...]\n\
             \n\
             VERBS:\n\
             \x20 create       Create a sandbox\n\
             \x20 ls           List sandboxes\n\
             \x20 get          Inspect a sandbox\n\
             \x20 wait         Wait for a sandbox to reach a terminal state\n\
             \x20 rm           Terminate a sandbox (alias: terminate)\n\
             \x20 clone        Clone a new sandbox from a snapshot manifest\n\
             \x20 resume       Resume a stopped sandbox\n\
             \x20 fork         Fork a running sandbox\n\
             \x20 exec         Run a command inside a running sandbox\n\
             \x20 shell        Open an interactive shell\n\
             \x20 attach       Attach to a running sandbox's console\n\
             \x20 logs         Read sandbox output\n\
             \x20 snapshot     Snapshot a sandbox"
        ),
        "create" | "sandbox-create" | "run" => println!(
            "USAGE:\n\
             \x20 rvisor sandbox create [OPTIONS] [-- CMD [ARGS...]]\n\
             \n\
             OPTIONS:\n\
             \x20 --image <REF>                Container image reference\n\
             \x20 --spec-digest <64-HEX>       Spec digest (admin `bare` runtime only)\n\
             \x20 --runtime <rvisor|bare|vivid>\n\
             \x20 --tier <on-demand|spot|batch>\n\
             \x20 --preemption <move|stop|terminate>\n\
             \x20 --within <DUR>               Batch start window (e.g. 5m, 1h)\n\
             \x20 --cpu <CORES>                CPU request (e.g. 0.5, 2, 250m)\n\
             \x20 --memory <SIZE>              Memory request (e.g. 256Mi, 1Gi)\n\
             \x20 --disk <SIZE>                Disk request (e.g. 10Gi)\n\
             \x20 --gpu <SPEC>                 GPU requirement (e.g. h100:1)\n\
             \x20 --dedicated                  Require a dedicated host\n\
             \x20 --region <REGION>            Preferred logical region (repeatable)\n\
             \x20 --regions <R1,R2,...>        Ordered multi-region preference list\n\
             \x20 --region-fallback            Allow automatic placement fallback across --regions\n\
             \x20 --require-region <REGION>    Required logical region (repeatable)\n\
             \x20 --arch <arm64|x86_64>        Required guest architecture\n\
             \x20 --os <linux>                 Required guest OS\n\
             \x20 --env <KEY=VALUE>            Environment variable (repeatable)\n\
             \x20 --tty                        Allocate a PTY\n\
             \x20 --no-wait                    Return immediately without waiting for ready\n\
             \x20 --wait                       Wait until the sandbox exits\n\
             \x20 --timeout <DUR>              Wait timeout (e.g. 30s, 5m)\n\
             \x20 --poll <DUR>                 Wait poll interval (e.g. 100ms, 1s)\n\
             \x20 --idle-timeout-ms <MS>       Idle timeout before auto-pause\n\
             \x20 --auto-pause                 Automatically pause when idle\n\
             \x20 --auto-resume                Automatically resume when stopped/paused\n\
             \x20 --egress-secret <NAME:HOSTS> Egress proxy secret mount (repeatable)\n\
             \x20 --env-secret <NAME>          Environment secret name (repeatable)\n\
             \x20 --bucket-mount <SPEC>        Cloud bucket mount `provider:bucket[/prefix]:mount_path[:ro|rw]`"
        ),
        "ls" | "ps" | "sandbox-ls" => println!(
            "USAGE:\n\
             \x20 rvisor sandbox ls [--wide] [--json]\n\
             \x20 rvisor ps [--wide] [--json]\n\
             \n\
             COLUMNS:\n\
             \x20 Default: ID NAME STATE IMAGE REGION TIER AGE\n\
             \x20 --wide:  adds WORKER RUNTIME"
        ),
        "get" | "sandbox-get" => println!(
            "USAGE:\n\
             \x20 rvisor sandbox get <job_id> [--json]"
        ),
        "wait" | "sandbox-wait" => println!(
            "USAGE:\n\
             \x20 rvisor sandbox wait <job_id> [--timeout <DUR>] [--poll <DUR>] [--wait-through-blackout] [--json]"
        ),
        "rm" | "terminate" | "sandbox-rm" => println!(
            "USAGE:\n\
             \x20 rvisor sandbox rm <job_id> [--grace <DUR>] [--json]"
        ),
        "fs" => println!(
            "USAGE:\n\
             \x20 rvisor fs stat <job_id> <path> [--follow-symlinks] [--as-root] [--json]\n\
             \x20 rvisor fs ls <job_id> [path] [--as-root] [--json]\n\
             \x20 rvisor fs mkdir <job_id> <path> [--parents] [--mode <MODE>] [--as-root] [--json]\n\
             \x20 rvisor fs rm <job_id> <path> [--recursive] [--force] [--as-root] [--json]\n\
             \x20 rvisor fs mv <job_id> <src> <dst> [--replace] [--as-root] [--json]\n\
             \x20 rvisor fs read <job_id> <path> [--offset <N>] [--max-bytes <N>] [--output <PATH>] [--as-root]\n\
             \x20 rvisor fs write <job_id> <path> [--input <PATH>] [--atomic|--no-atomic] [--mode <MODE>] [--create-parents] [--as-root] [--json]\n\
             \x20 rvisor fs watch <job_id> <path> [--recursive] [--as-root] [--json]"
        ),
        "exec" | "sandbox-exec" => println!(
            "USAGE:\n\
             \x20 rvisor exec <job_id> [--cwd <DIR>] [--env <K=V>] [--timeout <DUR>] [--snapshot] -- <CMD> [ARGS...]\n\
             \x20 rvisor exec start <job_id> [--detach] [--stream] [--workdir <DIR>] [--env <K=V>] [--timeout-ms <MS>] [--max-output-buffer-bytes <N>] [--json] -- <CMD> [ARGS...]\n\
             \x20 rvisor exec poll <job_id> <exec_id> [--json]\n\
             \x20 rvisor exec wait <job_id> <exec_id> [--poll-interval-ms <MS>] [--timeout-ms <MS>] [--json]\n\
             \x20 rvisor exec output <job_id> <exec_id> [--stdout-offset <N>] [--stderr-offset <N>] [--max-bytes <N>] [--json]\n\
             \x20 rvisor exec kill <job_id> <exec_id> [--signal <1..64>] [--json]\n\
             \x20 rvisor exec stream <job_id> <exec_id> [--json]"
        ),
        "logs" | "sandbox-logs" => println!(
            "USAGE:\n\
             \x20 rvisor logs <job_id> [--offset <BYTES>] [-f|--follow] [--json]"
        ),
        "shell" | "sandbox-shell" => println!(
            "USAGE:\n\
             \x20 rvisor shell [job_id] [OPTIONS] [-- CMD [ARGS...]]\n\
             \n\
             OPTIONS:\n\
             \x20 --image <REF>                Image for a new ephemeral shell\n\
             \x20 --spec-digest <64-HEX>       Spec digest for a new ephemeral shell\n\
             \x20 --cpu <CORES>                CPU request (e.g. 0.5, 2, 250m)\n\
             \x20 --memory <SIZE>              Memory request (e.g. 256Mi, 1Gi)\n\
             \x20 --tier <on-demand|spot>\n\
             \x20 --keep                       Do not terminate ephemeral sandbox on exit\n\
             \x20 --offset <BYTES>             Console output offset"
        ),
        "attach" | "sandbox-attach" => println!(
            "USAGE:\n\
             \x20 rvisor sandbox attach <job_id> [--offset <BYTES>] [--kill-on-close]"
        ),
        "snapshot" | "sandbox-snapshot" => println!(
            "USAGE:\n\
             \x20 rvisor snapshot create <job_id> [--mode stop|live|template] [--json]\n\
             \x20 rvisor snapshot rm <snap-id> [--tenant-id <N>] [--json]\n\
             \x20 rvisor sandbox snapshot <job_id> [--mode stop|live|template] [--json]"
        ),
        "snapshot-delete" => println!(
            "USAGE:\n\
             \x20 rvisor snapshot rm <snap-id> [--tenant-id <N>] [--json]"
        ),
        "clone" | "sandbox-clone" => println!(
            "USAGE:\n\
             \x20 rvisor sandbox clone <snap-id> [--tier <TIER>] [--cpu <CORES>] [--memory <SIZE>] [--no-wait] [--json]"
        ),
        "resume" | "sandbox-resume" => println!(
            "USAGE:\n\
             \x20 rvisor sandbox resume <job_id> [--snapshot-id <snap-id>] [--no-wait] [--json]"
        ),
        "fork" | "sandbox-fork" => println!(
            "USAGE:\n\
             \x20 rvisor sandbox fork <job_id> [--tier <TIER>] [--json]"
        ),
        "tunnel" | "forward" => println!(
            "USAGE:\n\
             \x20 rvisor tunnel create <job_id> <port> [--public] [--json]\n\
             \x20 rvisor tunnel ls <job_id> [--show-tokens] [--json]\n\
             \x20 rvisor tunnel rm <job_id> <port> [--json]\n\
             \x20 rvisor tunnel rotate <job_id> <port> [--json]\n\
             \x20 rvisor forward <job_id> <port> [--public] [--json]"
        ),
        "function" => println!(
            "USAGE:\n\
             \x20 rvisor function create <name> [--image <REF>] [--max-concurrency <N>] [OPTIONS]\n\
             \x20 rvisor function ls [--tenant-id <N>] [--json]\n\
             \x20 rvisor function get <name> [--tenant-id <N>] [--json]\n\
             \x20 rvisor function update <name> [--expected-revision <N>] [--max-concurrency <N>] [OPTIONS]\n\
             \x20 rvisor function status <name> [--tenant-id <N>] [--json]\n\
             \x20 rvisor function rollback <name> --to <N> [--tenant-id <N>] [--json]\n\
             \x20 rvisor function retire <name> <revision> [--tenant-id <N>] [--json]\n\
             \x20 rvisor function rm <name> [--tenant-id <N>] [--json]\n\
             \n\
             NOTE: `--json` prints fields known to this CLI."
        ),
        "group" => println!(
            "USAGE:\n\
             \x20 rvisor group create <name> --world-size <N> --image <REF> [OPTIONS] [-- CMD [ARGS...]]\n\
             \x20 rvisor group get <group_id> [--json]\n\
             \x20 rvisor group ls [--limit <N>] [--cursor <CURSOR>] [--json]\n\
             \x20 rvisor group delete <group_id> [--json]\n\
             \n\
             CREATE OPTIONS:\n\
             \x20 --placement <gang|independent>\n\
             \x20 --locality <none|same_host|same_az|spread>\n\
             \x20 --anti-affinity-host\n\
             \x20 --fate-sharing <independent|terminate_group|checkpoint_restart>\n\
             \x20 --gpu <SPEC>                 GPU requirement (e.g. h100:4)\n\
             \x20 --gpu-interconnect <none|pcie|nvlink|nvswitch|nvlink_fabric>\n\
             \x20 --regions <R1,R2,...>        Ordered multi-region preference list\n\
             \x20 --region-fallback            Allow automatic placement fallback across --regions\n\
             \x20 --tier <on-demand|spot|batch>\n\
             \x20 --vcpus <N>                  vCPUs per member\n\
             \x20 --ram-mib <N>                RAM MiB per member"
        ),
        "workflow" => println!(
            "USAGE:\n\
             \x20 rvisor workflow <create|ls|get|update|rm|run|runs|run-get|cancel|step> [ARGS...]"
        ),
        "cron" => println!(
            "USAGE:\n\
             \x20 rvisor cron create <name> --expr <EXPR> --target-function <FN> [OPTIONS]\n\
             \x20 rvisor cron ls [--tenant-id <N>] [--json]\n\
             \x20 rvisor cron get <cron-id> [--tenant-id <N>] [--json]\n\
             \x20 rvisor cron update <cron-id> [OPTIONS]\n\
             \x20 rvisor cron rm <cron-id> [--tenant-id <N>] [--json]"
        ),
        "domain" => println!(
            "USAGE:\n\
             \x20 rvisor domain <create|get|verify|revoke> <hostname> [ARGS...]"
        ),
        "token" => println!(
            "USAGE:\n\
             \x20 rvisor token create [--service <ID>] [--label <LABEL>] [--tenant-id <N>] [--json]\n\
             \x20 rvisor token ls [--service <ID>] [--tenant-id <N>] [--json]\n\
             \x20 rvisor token rm <token_id> [--service <ID>] [--tenant-id <N>] [--json]"
        ),
        "local" => println!(
            "USAGE:\n\
             \x20 rvisor local up [OPTIONS]          Start the local control-plane + worker stack\n\
             \x20 rvisor local smoke [OPTIONS]       Run the local end-to-end smoke check\n\
             \x20 rvisor local dashboard [OPTIONS]   Start the local dashboard proxy"
        ),
        "local-up" => println!(
            "USAGE:\n\
             \x20 rvisor local up [--mode auto|real|sim] [--workers <N>] [--worker-kind warden|vivid]\n\
             \x20   [--listen <HOST:PORT>] [--startup-timeout <DUR>] [--edge] [--pager|--no-pager]\n\
             \x20   [--pid-file <PATH>] [--env-file <PATH>] [--log-dir <DIR>] [--state-dir <DIR>] [--json]"
        ),
        "local-smoke" => println!(
            "USAGE:\n\
             \x20 rvisor local smoke [--mode auto|real|sim] [--workers <N>] [--startup-timeout <DUR>] [--json]"
        ),
        "dashboard" | "local-dashboard" => println!(
            "USAGE:\n\
             \x20 rvisor local dashboard [--listen <HOST:PORT>] [--api-url <URL>] [--api-key <KEY>]\n\
             \x20   [--api-key-file <PATH>] [--static-dir <DIR>]"
        ),
        "worker" | "worker-join" => println!(
            "USAGE:\n\
             \x20 rvisor worker join [--config <PATH>] [--api-internal-url <URL>] [--join-token <TOK>|--attestation aws|gcp]\n\
             \x20   [--region <REGION>] [--az <AZ>] [--spot] [--supervise auto|systemd|background] [--dry-run] [--json]"
        ),
        "admin" => println!(
            "USAGE:\n\
             \x20 rvisor admin <workers|release|control-plane|fleet|tenant|ingress|machines|quotas|alias> [ARGS...]"
        ),
        "workers" | "admin-workers" => println!(
            "USAGE:\n\
             \x20 rvisor admin worker <ls|drain|uncordon|rm|onboard-ssh> [ARGS...]\n\
             \x20 rvisor admin workers [--json]"
        ),
        "release" | "admin-release" => println!(
            "USAGE:\n\
             \x20 rvisor admin release publish --version <V> --dir <PATH> [--arch x86_64|arm64]\n\
             \x20   [--s3 s3://bucket/prefix] [--endpoint <URL>] [--region <R>] [--signing-key <PATH>] [--out-dir <PATH>] [--json]"
        ),
        "control-plane" | "admin-control-plane" => println!(
            "USAGE:\n\
             \x20 rvisor admin control-plane onboard-ssh <ssh-url>... [--region <R>] [--edge <ssh-url>...] [--dry-run] [--json]"
        ),
        "fleet" | "admin-fleet" => println!(
            "USAGE:\n\
             \x20 rvisor admin fleet probe <ssh-url>... [--from-file <hosts.txt>] [--out <fleet.toml>]\n\
             \x20 rvisor admin fleet diff <fleet.toml> [--json]\n\
             \x20 rvisor admin fleet apply <fleet.toml> [--dry-run] [--json]\n\
             \x20 rvisor admin fleet status <fleet.toml> [--json]\n\
             \x20 rvisor admin fleet login <fleet.toml> [--config-out <PATH>] [--json]"
        ),
        "quotas" | "admin-quotas" => println!(
            "USAGE:\n\
             \x20 rvisor admin quotas [--tenant-id <N>] [--json]"
        ),
        "alias" | "admin-alias" => println!(
            "USAGE:\n\
             \x20 rvisor admin alias <ls|get|set|rm> [ARGS...]"
        ),
        "tenant" | "admin-tenant" => println!(
            "USAGE:\n\
             \x20 rvisor admin tenant <ls|create|get|keys|issue-key|quotas> [ARGS...]"
        ),
        "ingress" | "admin-ingress" => println!(
            "USAGE:\n\
             \x20 rvisor admin ingress <route-upsert|route-delete|lookup|domain-register|domain-get|domain-verify|domain-revoke|acme-set|acme-get|cert-store|cert-ls|cert-get> [ARGS...]"
        ),
        "health" => println!("USAGE:\n  rvisor health [--json]"),
        "version" => println!("USAGE:\n  rvisor version [--server] [--json]"),
        "whoami" => println!("USAGE:\n  rvisor whoami [--json]"),
        "login" => {
            println!("USAGE:\n  rvisor login\n\nConfigure RVISOR_API_URL and RVISOR_API_KEY.")
        }
        "logout" => println!("USAGE:\n  rvisor logout\n\nClear stored API credentials."),
        "deploy" => println!("USAGE:\n  rvisor deploy [PATH]\n\nDeploy an application to rvisor."),
        "serve" => println!("USAGE:\n  rvisor serve [PATH]\n\nServe an application locally."),
        "image" => println!("USAGE:\n  rvisor image <ls|get|rm> [ARGS...]"),
        "build" => println!("USAGE:\n  rvisor build <create|ls|get|rm> [ARGS...]"),
        "volume" => println!("USAGE:\n  rvisor volume <create|ls|get|rm> [ARGS...]"),
        "secret" => println!(
            "USAGE:\n\
             \x20 rvisor secret set <name> (--value <v> | --value-stdin | --value-file <path>) [--description <d>] [--allowed-host <h>] [--json]\n\
             \x20 rvisor secret get <name> [--json]\n\
             \x20 rvisor secret ls [--cursor <c>] [--limit <n>] [--json]\n\
             \x20 rvisor secret delete <name> [--json]"
        ),
        "billing" => println!(
            "USAGE:\n\
             \x20 rvisor billing usage [--start-unix-ms <ms>] [--end-unix-ms <ms>] [--json]\n\
             \x20 rvisor billing ledger [--start-unix-ms <ms>] [--end-unix-ms <ms>] [--cursor <c>] [--limit <n>] [--json]"
        ),
        _ => print_root_help(),
    }
}
