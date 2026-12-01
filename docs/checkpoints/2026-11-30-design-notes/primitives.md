> Sanitized copy of the owner's design note as of 2026-11-30 (host, account, and fleet-operation details removed).

# Compute and data primitives

Status (2026-11-29, 10:45): the owner sent this batch at about 23:20 on 2026-11-28 to discuss before any
lead got it, and there have been ten rounds of answers since. The data half is decided far enough to
build and a `data` lead has been on it since 02:56 on 2026-11-29. The
compute half (functions, workflows, cron, the `batch` tier, the service) was design only until gate G1
passed; G1 passed on arm64 on 2026-11-29 and issue 210 opened the compute half to the control and devex
swaths. The discussion is still open, so "Open" at the end is live.

Everything under "The owner's list" and "Decided" is the owner's. Everything under "Reading" is Claude's
and was put to the owner; parts the owner answered are marked.

## The owner's list

Compute:

- "functions `@rvisor.Function()` (compute heavy, local data light, kind of wants an implicit warm pool,
  modeled after Modal Functions)"
- "workflows (modeled after temporal but we should have the better sdk)": "can define top-level
  workflows as graphs of functions with dependencies and durable retry and state and so forth"; "SDK
  wise i wanna say it looks something like a `@rvisor.Workflow()` with `@rvisor.Step()` auxiliary
  annotated functions"; "steps have durable execution and auto-snapshot/retry policies (i anticipate the
  exact policy of how/when to be hill-climbable for performance)"; "previous steps that succeed will
  just carry state forward, otherwise it will retry from previous steps"; "supports fanouts, loops,
  etc"; "top-level Workflow object can be started, paused, resumed, forked, whatever"
- "cron jobs: `@rvisor.Workflow(trigger=Cron(...))`", "or if you dont care about the semantics,
  `@rvisor.Function(trigger=Cron())` works the same way"
- "batch jobs: `w = my_workflow.start(schedule='batch')` or something"; "this is in addition to `spot`
  and `general` that uses fleetwide task heuristics to try to schedule in times of low fleet
  utilization"
- "note functions and workflow steps are `schedule='spot'` by default"

Data and I/O ("aren't necessarily based on blob storage at all"):

- "`rvisor.Queue()`: high TPS (>1m/s). see below (can we optimize it more if we know there's only one
  reader? maybe polling is better?)"
- "`rvisor.Ring()`: high TPS (>1m/s) thingy". "my proposed design: ring buffer (treat it like an append
  log). consumers read an offset and are valid as long as they have caught up. ring buffer entries
  contain sequence number. if they've fallen behind by QUEUE_LEN or more, consumers get an error
  message. by default, per-reader reads consume entire batch from reader pointer to current tail and
  move reader pointer to tail. polling can be massively improved by disaggregating queue movement from
  actual network sends (but it's still ultimately network bound"
- "`rvisor.Dict()`: serializable RWlocking kv dict among connections, also should be turbo high TPS (or
  at least should have some SLA on (TPS * # connections) as a fixed quantity or something, shrug). might
  literally be redis, who knows, or maybe we can cook something similar."
- "`rvisor.Lock()` and `rvisor.RLock()` and `rvisor.Counter()`: self explanatory distributed primitives,
  must have high TPS, must be region robust, etc"; "locks become leases for free with `Lock(ttl=...)`
  and `lock.check() -> LockTakenError, LockExpiredError` and whatever idk"
- "counters and dicts need to be some type of crdt oops"
- "`rvisor.Future()`: can be passed around, people can await it"; "`handle, control =
  rvisor.Future()` or something"; "you can give other people `handle` and they can `await handle`";
  "you can `control.result(...)` or `control.err()` or something"; "kinda just promises and async shit
  but distributed"

The API spellings are flavour, not specification (the owner's standing rule on examples).

## Decided (owner, 2026-11-28, about 23:45)

- A `data` lead: "sure, i think at this point enough foundation exists for the `data` lead to dj
  freestyle all of this stuff".
- When a write is acknowledged. Proposed by Claude: Ring, Queue and Dict acknowledge from the leader's
  memory by default (a leader crash can lose the last few milliseconds), `durable=True` waits for a
  quorum; locks and futures always wait for a quorum. Owner: "hmm... seems ok".
- Locks and regions. Proposed by Claude: a lock has a home region and its quorum spans that region's
  zones; quorum across regions is opt-in and pays wide-area latency. Owner: "seems ok; this gives us
  some incentive to build out a vpc / subnet primitive for scheduling sandboxes in the same region or
  data center or az or whatever".
- Dict: "maybe we have a `consistency='strong'` option for serializable and otherwise do crdt? would
  folks expect this? this is basically mini-dynamodb". The working choice; the question in it is open
  (see Open).
- Counter: "yeah crdt is fine, again with `consistency='strong'` for folks that need exactness i
  suppose?"
- Ring: "the more reuse the better" (of the shared-memory `rvisor-ring` already on main).
- Locks, read-write locks and leases: "generalizing would be great" (from the volume service's leases).
- Queue as a Ring with one shared cursor, cheaper with a single reader: "shrug okie dokie".
- Future: "log seems correct, but futures also support fanout so we should make sure the notification
  from our control plane fires at-least-once to everyone".
- Functions: "modal functions have pretty good dx with `f.remote()` (as sync blocking i think?) and
  `f.spawn()` as async nonblocking or something like this. worth copying homework potentially?"
- Workflows: "the only back-of-office thing to optimize here is O(1) info about the entire workflow
  instead of having to crawl a dag. i hope to be able to resolve the workflow and the current status of
  a run in O(1) network calls basically; this is possible with an append log and an at-commit-time
  workflow graph resolver so im not too worried i think".
- Cron: "the cron object needs to be able to resolve 'at-least-once' and 'cancel-existing-run'
  semantics as orthogonal configs".
- Batch: "'within' sounds good; this SLA should determine when the thing is started and not when it
  ends (since we can't predict that)".
- The tier `general` is `on-demand` (`spot.md`). The ladder is `on-demand`, `spot`, and `batch` once it
  exists.

Second round (owner, 2026-11-29, about 00:00):

- A batch job whose `within` runs out while the fleet is still busy: "starts as spot".
- Names: "we should be able to name things in general (to which i would agree, otherwise dashboards on
  rvisor would suuuuck)". What happens to an object nobody named was not answered; the owner said the
  question came without enough context (see Open).
- Values as bytes on the wire with the SDK doing the encoding, Python defaulting to pickle, large values
  spilling to the blob store: "seems ok".
- Crate names for the data swath proposed by the lead and brought to the owner with its first contract
  pull request: "yea that seems fine". (That was the process. The names themselves the owner let
  stand in the tenth round.)

Owner ideas from the second round, not decisions:

- Data services as jobs: "it'd be cool if you can spawn the ring (and other data/io things) like a
  normal `job` on `on-demand` capacity lol. it always struck me as odd that modal doesn't modal itself
  if that makes sense; does it make sense in this case? if not, why?"
- Shared types across languages: "is there a prerogative for using protos? i think at the very least
  we'll need to do code generation between rust and python to sync contracts and shared types but
  whether we do protos or not is kind of up in the air".
- On Dict and Counter consistency the owner asked what the configuration space is: "wait there is impl
  difference between strongly consistent and yes/no merging and one-leader-only?"

Third round (owner, 2026-11-29, about 00:10):

- Unnamed objects die with what created them: "yea these are ephemeral".
- The configuration space for Dict and Counter (one leader inside a region, the knob across regions):
  "this distinction seems ok, but is `consistency='strong'` a misnomer perhaps then?" The split is
  accepted; the name of the knob is open.
- SDK shape, to be judged by the owner once the tradeoffs are laid out: "i think modal does its object
  hierarchy a little differently, i.e. `modal.App()` -> `app.Function()` etc, we should weigh the
  tradeoffs and then i'll make a judgment"; "this mostly matters wrt. how we structure the SDK, the
  backend considerations for ephemeral stuff is the same".
- Data services are not sandboxed jobs: "oh wait yeah these guys probably don't need to be / shouldn't
  be straight container tasks". And a roadmap idea with it: "`rvisor-warden` is really only in service
  to `runtime='rvisor'` type tasks, we could expose `runtime='vm'` (future `rvisor-vm` misnomer crate
  incoming) and `runtime='bare'` or something as roadmap items".
- Asked: "what does gRPC buy in our current schemes and systems? what are the alternatives?"

Fourth round (owner, 2026-11-29, about 00:20):

- The knob's name: "`consensus='regional'/'global'` then i guess?" The owner wrote `consensus` where
  Claude's candidates said `consistency`; taken as written, and tepid.
- SDK shape: "sure; i reckon it's obvious but we should just also adopt the pattern"; "if it's just a
  bare `rvisor.Function()` i guess in that case it's very obviously an ephemeral fucntion"; "otherwise
  `rvisor.App("namehere")` does just fine". So: an explicit, named `App` for anything that is deployed
  and kept, and the flat spellings for ephemeral things.
- Runtimes: "`vm` gpu sandboxes would be cool yea; `bare` for our own services is good dogfooding.
  runtime can also be reused for functions/steps as well (why not lol)". And: "we should reserve a
  runtime byte now yea" (pull request 97: byte 146 of the create record).
- Image builds: "we should also reserve a job type for building multistep images; i kinda just think
  this is a workflow + snapshotting at the end but we need to add dockerfile and oci parsing support at
  the very least i think" (pull request 97 reserves the kind; issue 99 asks the storage lead for the
  Dockerfile parser and registry pulls).
- The SDK edge: "hoo eww json kinda smells when it's just between backend services and themselves and
  the SDK. we'll want to probably gRPC everything just for perf / byte efficiency (unless there's other
  alternatives here that are more compact etc) and expose a `v1/frontend/*` for displaying shit (that
  way we avoid having to design for different scenarios within the same endpoint)". Decided: binary
  between the SDKs and the backend and between services; a separate JSON surface for display. Not
  decided then: which binary protocol. Settled by measurement on 2026-11-29 (issue 98): the project's
  own frames, `RVRP`.

Fifth round (owner, 2026-11-29, about 00:35):

- Image builds snapshot after every step: "yep snapshotting every step is correct". What a snapshot
  holds is a choice per step and per call, and the discussion of incremental against full snapshots
  that followed is in `contracts.md` section 3 ("Parts of a snapshot, and delta against full").
- The protocol at the SDK edge: "if we can deliver the same guarantees as grpc i'd rather just
  handroll. good benchmark target yea". So the project's own frames are preferred if they meet gRPC's
  guarantees, and gRPC is the benchmark target (issue 98 lists the guarantees to meet). Met and
  measured on 2026-11-29: see "Open", item 2.
- The knob's word: "i think 'consensus' is the right word but please tell me if you think otherwise".
  Claude thought otherwise, mildly, and said so (below). Settled in the sixth round: "consistency it
  is then, shrug". The knob is `consistency='regional'|'global'`.
- `bare`: "'bare' should be admin only (whatever that means)". Claude's reading of admin: a role on
  the API key that belongs to the fleet's operator, as opposed to a tenant's key.
- Consistency per object or per operation: "consistency is usually on the per-object level but for
  the operations that support it you could try to force consistency maybe? is that how things work?
  wouldn't you eat network lag race or at least partition yourself on timeout (i guess that's the
  point)?" Answered in "Reading: forcing consistency on one operation".

Sixth round (owner, 2026-11-29, about 00:45), mostly on snapshots, written up in `contracts.md`
section 3: "consistency it is then, shrug"; a GPU part without the memory part cannot exist ("oops,
yea, i guess `.snapshot(gpu=True)` can't exist"); the warden repacks asynchronously ("repacking:
warden doing it async makes sense"); "steps delta and final image full by default is correct; scatter
we can shelve for the time being".

Seventh round (owner, 2026-11-29, about 00:50), on snapshots, in `contracts.md` section 3: wide fork
trees are a real workload; the target is deltas that restore as fast as full snapshots and cost about
the same to collect; measure the staging tier at the family sweep (issue 100).

Eighth round (owner, 2026-11-29, about 00:58), two additions to the list:

- `BlobProfile`: "we should have an idea of a `BlobProfile` that we can staple to images. for certain
  job types it's written at certain times - for example you could imagine that functions should get a
  `BlobProfile` written from first boot to exit or something like that so function scaleup instances
  preload warm; sandbox snapshot restores might want a BlobProfile as well, and so forth". Written up
  in `contracts.md` section 3.
- A missing compute primitive: "we don't really have a compute primitive for something resembling a
  long lived http server (i.e. an inference middleware); is that a problem? like we basically want
  sandbox-ish long ass connectivity but function-ish dx"; "and also public endpoints / static ip / etc
  which we don't have either, whoops! more shit for the roadmap". See "Reading: a service".

Ninth round (owner, 2026-11-29, about 01:09), on those two:

- `BlobProfile`: "agreed on all", to the reading in `contracts.md` section 3.
- The service's identity: "address/name/service identity seems trivial, but we might have to hide it
  behind a config at the `rvisor.App()` level, lest us make a `rvisor.Server()` kind of thing". Not
  settled; the options are under "Reading: a service".
- Balancing: "load balancing policies can/should just be configured on the app/server level"; "im
  tempted to let people pass in their own lambdas and just cloudpickle it over but that seems like a
  gaping security hole".
- Names and certificates: "dns / domains / cert stuff / dedicated service url is all orthogonal
  networking work that i trust will get resolved; what complexities are here that i should know
  about?" Answered under "Reading: a service".
- Shared-address ingress, decided: "will definitely need a proxy as something that the networking
  folks build, but otherwise we should be able to configure to be public ipv6 or dedicated url as
  well. i don't see why not". Issue 101 (`[to:network]`).

Tenth round (owner, 2026-11-29, about 10:40):

- Crate names, decided for now: "crate names are ok for now". That covers `rvisor-rpc` and the data
  swath's four (`rvisor-lease`, `rvisor-infra-data`, `rvisor-worker-data`, `rvisor-warden-data`).
- Where the service lives: "service: as part of app config maybe? how does modal do it?" Answered
  under "Reading: a service" ("How Modal spells it"), and then decided at 10:46: asked "Spell a
  service as one @app.server(...) decorator on the app, as Modal now does?", the owner answered "Yes,
  do that". The yes covers the spelling.
- Authentication, decided at about 10:47: "service authed be default". A server takes a token unless
  it says otherwise.
- The URL: "for url modal always gives you a giant ugly slug for free (eg.
  {workspace}-{env}-{name}-.modal.run or something i dont remember go check) and you can bring your own
  domain". Claude's reading: every service gets a generated name under the platform's domain at no
  cost and without asking, and a tenant can attach a domain of its own. That is exposure's first and
  third settings below, and the owner has now said them.

## Reading: a service

Not a problem, and it names something the design already lists as missing: how a job kind with many
replicas maps to jobs (`contracts.md` section 5).

- A function and a service are one thing with two front doors: a pool of replicas cloned from one
  template, with a scaling policy, deployed with an app. A function's pool is fed by a queue and scales
  on its backlog; a service's pool is fed by connections and scales on what is in flight. Template,
  clone, `BlobProfile` preload, deploy unit and tiers are shared.
- The connectivity is already what every sandbox gets (`contracts.md` section 10): a NIC, exposed
  ports, TLS run by the warden with the worker signing, connections that survive a move, and a public
  address of its own where it has one. Reserved egress addresses for a tenant are there too.
- Missing for a service: an address and a name that belong to the service and not to one replica;
  spreading connections over replicas and taking a draining one out; a scaling signal from connections
  or requests in flight; starting from zero; public DNS names, custom domains and their certificates; a
  reserved ingress address that outlives every replica.
- Starting from zero can use what rvisor owns: the worker switch holds the first packets for a service
  with no replica there and replays them into the clone's NIC when it attaches, so the client waits
  one clone and no retransmission, with no proxy holding connections.
- Shared-address ingress is decided (ninth round): the network swath builds the proxy tier, since
  public HTTP services cannot each have an IPv4 address.

Where it lives in the SDK. Decided by the owner on 2026-11-29 (tenth round): one `@app.server(...)`
decorator on the app, as Modal's Servers are spelled. The three spellings that were weighed, over one
backend record:

- On the app: `rvisor.App("name", serve=...)`. No new noun. It makes an app one service, and the app
  stops being a namespace of unlike members: a second served thing (an admin port, a metrics page) or
  a function on another image means a second app, and whatever they share needs a level above the app.
- Its own noun, `rvisor.Server()`: plain to read, and a third thing beside Function and Sandbox with
  the same pool underneath.
- A front door on the function (Claude's lean, and the spelling the owner chose at 10:46):
  `@app.server(port=...)`, whose body runs once per
  replica and starts the server, in the manner of Modal's `web_server`. The app stays a namespace and
  holds the defaults its members inherit (domain, exposure, balancing). An app with one served member
  answers on the app's name alone, which is the owner's app-level identity as the short form. Without
  an app it is ephemeral like every flat spelling: a URL that lasts one run.
- Whichever is spelled, the control plane holds one record per pool (template, scaling, front door,
  balancing, exposure), and a function and a service differ only in the front door.

How Modal spells it (its documentation as read on 2026-11-29: the guides "Web Functions", "Servers",
"Endpoints", "Web endpoint URLs", "Proxy auth tokens", "Tunnels"). It has two generations:

- Web Functions, the older one: decorators stacked on a function, `@app.function(...)` outermost
  (image, `min_containers`, `max_containers`, `buffer_containers`, `scaledown_window`), then
  `@modal.concurrent(max_inputs=, target_inputs=)`, then the front door innermost:
  `@modal.web_server(port, startup_timeout=, label=, custom_domains=, requires_proxy_auth=)`,
  `@modal.asgi_app(...)`, `@modal.wsgi_app(...)` or `@modal.fastapi_endpoint(...)`. Nothing about the
  web side is set on `modal.App(...)`. Requests go through the function's input queue and wait when
  every container is busy; limits are 200 requests a second per function and 4 GiB per request body.
  Public unless `requires_proxy_auth=True`.
- Servers, the newer one: `@app.server(port=, unauthenticated=, startup_timeout=, target_concurrency=,
  max_concurrency=, min_containers=, max_containers=, buffer_containers=, scaleup_window=,
  scaledown_window=, exit_grace_period=, routing_region=, compute_region=)` on a class whose
  `@modal.enter()` method starts the process. One decorator on the app carries every setting; a
  `modal.Server` class exists and is not constructed by hand. Requests pass a stateless reverse proxy
  with no queue: 503 with no container up, 429 over `max_concurrency`. Authentication is required
  unless `unauthenticated=True`. "Endpoints" are a managed inference product built on Servers, made
  from the command line.
- Balancing is not the user's to configure in either. What a Server offers: a routing region, a
  best-effort affinity key sent as a request header (`Modal-Routing-Affinity-Key`), and sticky
  sessions by a decorator (`@modal.sessioned()`).
- URLs: `https://<workspace>[-<environment suffix>]--<label>.modal.run`, the label defaulting to
  `<app>-<function>` in lowercase with dashes, `-dev` appended for an app being served from a
  terminal. A label over 63 characters is cut to 56 and gets six hex digits of its SHA-256. `label=`
  overrides it. Web services sit on `modal.run` and tunnels on `modal.host`, both apart from
  `modal.com` (item 3 of the costs below).
- A tenant's own domain: registered in the workspace's settings, then named on the web decorator as
  `custom_domains=[...]` (several allowed; apex, subdomain or wildcard). The tenant points a CNAME at
  a per-region target; certificates are issued and renewed for them, the first request paying one to
  two seconds. Paid plans only. The generated URL keeps working beside it.
- Tunnels: `modal.forward(port)` gives a random public HTTPS URL, or with `unencrypted=True` a raw
  TCP host and port. No static address is documented.

What that says for rvisor (Claude's reading, put to the owner at 10:45 on 2026-11-29; the owner took
the spelling and the auth default within minutes): Modal moved
from the front door on a function to a thing declared on the app with all of its settings in one
decorator, `@app.server(...)`, and flipped the default to authenticated when it did. That is the
owner's "part of app config" and "a Server kind of thing" at once: the noun exists, it hangs off the
named app, and the app's constructor stays free of per-service settings, so an app can hold two
servers. Decided (10:46): the spelling, `@app.server(port=..., ...)`, with `rvisor.App(...)` holding
only defaults its servers inherit. Decided (10:47): authenticated unless the server says otherwise;
the word for that (`public=True` here, `unauthenticated=True` at Modal) is the devex lead's. Decided
(tenth round): the generated URL always, and a tenant's own domain beside it. Still Claude's
recommendation: the tenant's domains as a list on the same decorator, and balancing as a named policy
on the decorator, where Modal gives no choice.

Balancing:

- A named set of policies, set on the member with a default on the app: round robin; least in flight
  (the default for HTTP); a hash of a header, a cookie or the client's address, with a bound so that a
  hot key cannot pin one replica; least loaded by a number the replica reports.
- The reported number is what replaces the lambda. The user's code works out its own score inside its
  own sandbox (queue depth, free GPU memory, how warm a cache is) and writes it to a file of the guest
  interface (`contracts.md` section 11); the balancer only takes the least. No tenant code runs in the
  proxy.
- What is wrong with the lambda is where it would run, not the pickle: tenant code inside a proxy that
  every tenant's traffic passes through. Nothing first-party unpickles a tenant's bytes today (values
  are bytes on the wire, round two), and the lambda would be the first exception. Arbitrary routing
  stays possible where it is safe: as the tenant's own served member in front of the pool, which lists
  the pool's replicas and dials them over the private network. One more hop, no hole. A WebAssembly
  policy in the proxy (the mechanism of the scheduler plugins, `contracts.md` section 7) is the
  contained form of the lambda and is no longer a Python lambda; shelved.

Exposure (Claude's reading of the owner's "public ipv6 or dedicated url"), a setting on the member:

- a URL through the shared proxy, the default, since it is the only one every client can reach;
- a public IPv6 address with no proxy in the path: any port, any protocol, and unreachable for a
  client with no IPv6;
- a dedicated URL: the tenant's own domain, through the same proxy;
- later, an address reserved for the service.

What names, certificates and addresses cost (the owner asked what to know about):

1. Where TLS ends decides what the balancer can see. As sketched in `contracts.md` section 10 the
   proxy reads the server name and carries encrypted bytes to the warden, so no shared process holds a
   tenant's keys or plaintext. It then balances per connection: an HTTP/2 or gRPC client's one
   connection stays on one replica for its life, the only load signal is the connection count, and
   starting from zero holds a connection and not a request. Balancing per request needs something
   that reads requests before a replica is chosen: the shared proxy ending TLS (every tenant's
   plaintext through one process; keys can stay with a signer), or a router per service inside the
   tenant's boundary behind the pass-through proxy (first-party code, one tenant, one more hop).
   Measured by the network lead (issue 101, pull request 131; the repo's
   `crates/rvisor-infra-edge/BENCHMARKS.md` section 4; one x86-64 host under WSL2, loopback, each
   proxy on one thread, HAProxy 2.8 in the same run), and the measurement settles it as both: the
   shared edge passes through (311 thousand requests a second per core, level with HAProxy's
   pass-through and 5.1 times the shared proxy ending TLS, no tenant key or plaintext in it), and a
   pool that needs per-request balancing gets the per-service router. With eight replicas behind one
   HTTP/2 connection, pass-through alone left seven idle (p99 21.2 ms); the router spread load to
   within 1.05x (p99 7.3 ms) for 87 microseconds more than a shared proxy ending TLS would add.
   Starting from zero held a 50 ms clone at 52.5 ms to first byte either way (the proxy holding the
   hello on the shared address, the switch holding the SYN on a public IPv6 address). Not measured:
   more than one host, more than one proxy thread.
2. A name under the platform's domain has to be one label (`member--app--tenant.<domain>`), because a
   wildcard certificate covers exactly one label; a label holds 63 bytes, so long names need a rule.
   In return one wildcard record and one certificate serve every service, and creating one writes no
   DNS record and requests no certificate.
3. That domain has to be a registered domain of its own, apart from the API's and any console's, and
   on the Public Suffix List. Otherwise browsers treat every tenant's service as one site (cookies
   cross tenants, and a tenant's page shares a site with a login), and one tenant's phishing page gets
   the whole domain blocklisted. It is a first-day choice, since changing it changes every URL, and it
   needs the owner to register the domain.
4. A tenant's own domain needs proof of ownership (a TXT record) before anything is served on it, or
   one tenant claims another's name; a certificate per domain from an ACME issuer, with its rate
   limits and a challenge the proxy has to answer on port 80; and a rule for the CNAME a tenant leaves
   behind after deleting a service, which is a takeover if another tenant can claim the name.
5. "Static IP" is two products. Inbound, an address the service keeps for a customer's firewall or
   DNS: it belongs to one region (`contracts.md` sections 10 and 12), so a service in two regions has
   two unless the operator announces its own prefix. Outbound, the tenant's reserved egress address,
   which section 10 already has.
6. IPv6 alone is not enough for anything public: some corporate networks, home providers and hosted
   CI runners have none.
7. Long-lived connections (WebSocket, server-sent events, gRPC streams) meet scale-down, proxy upgrades
   and moves. On the pass-through leg a client connection dies with its edge node, and every edge
   upgrade is a bounded drain and then a reset (`milestones.md`, M6 decision 6); scale-down needs a
   drain period per service.
8. Public by default, or behind a token the proxy checks before a request reaches a replica: a product
   choice. It also decides whether a stranger's port scan can start replicas from zero and run up a
   bill.

## Reading: three mechanisms under nine names

| mechanism | what it gives | what sits on it |
|---|---|---|
| the replicated log (`rvisor-infra-log`, the control swath's) | one order everybody agrees on; a write costs a quorum round trip | Lock, RLock, leases, Future, a `global` Dict or Counter, the workflow journal, cron triggers |
| a bounded log with one leader per ring; readers fetch from their cursor to the tail | throughput counted in bytes, not operations | Ring, Queue, a function's input queue |
| a merge layer (CRDT) | writes land locally and replicas converge | the default Dict and Counter |

"The replicated log" here means a group of the log library, not necessarily the group the scheduler
itself runs on (Open 5). Where the merge layer applies is narrowed in "the configuration space" below:
between regions only.

Two of the three exist or are in flight: the replicated log (pull request 91) and, on one machine, the
shared-memory ring (`rvisor-ring`, with the storage lead's committed numbers: 13.97 million 64-byte
messages a second single-producer single-consumer, a 561 ns median round trip when spinning against
50.4 µs through an eventfd wake; not re-run by Claude).

## Reading: each data primitive

- Ring. The owner's design is a log partition with retention by count. Splitting "the tail moved" from
  "bytes were sent" is what a reader-driven fetch does: producers append and the leader advances the
  tail; a reader asks for everything from its cursor to the tail in one reply. Over a network, a
  million messages a second is a question of bytes (a million 100-byte messages is 100 MB/s), so the
  unit to optimise is the batch per round trip. A reader spins while fetches return data and parks on a
  long poll when one returns nothing, the same adaptive rule `rvisor-ring` uses. When every party is
  on one worker the ring can be the shared-memory one with no network at all.
- Queue. A Ring with one cursor shared by competing readers, plus claims and acknowledgements so a
  message taken by a reader that dies comes back. With one reader there is nothing to claim: it is a
  Ring with a single reader.
- Lock, RLock, lease. The volume service already has file and directory leases, byte-range locks,
  recall and handover on main; generalise that instead of building a second lock service. A lease
  checked with `lock.check()` is still unsafe on its own, because the holder can stall between the
  check and the act. Two things make it safe: a fencing token that grows with every grant, for systems
  outside rvisor; and, for holders inside a sandbox, the warden holding the lease on the guest's behalf
  and stopping the guest at expiry, which is the same rule the project already has for moves (no split
  brain).
- Dict. "Serializable with read-write locks" and "CRDT" are two objects behind one name. Global: one
  leader for the whole Dict applies operations in order, which is serializable without further
  machinery and gives the Dict a fixed budget of operations a second shared by all its connections
  (the owner's "TPS × connections" as a fixed quantity). Default: the same single leader inside a
  region, and a last-writer-wins merge between regions.
- Counter. Default: one leader inside a region; between regions each keeps its own tally and `get` is
  the sum, exact once the regions have talked. Global: one home leader for the world, which is what a
  bound ("never below zero"), compare-and-set or a total that is exact right now needs.
- Future. A write-once cell in the replicated log with the read end (`handle`) and the write end
  (`control`) as separate capabilities. The first write wins. A function call's result and a workflow
  step's result are this same object.

## Reading: compute

- Function is a second `JobKind`. The warm pool is mostly clone: a function is a template snapshot
  taken after its imports ran, and an invocation clones it. Whether to also keep idle instances is one
  benchmark (clone latency against the cost of idle instances). Inputs arrive on a Queue and the call
  returns a Future, so functions are built on the data primitives.
- Workflow. Temporal makes workflow code durable by replaying it deterministically against a history,
  which is where its determinism rules and versioning trouble come from. rvisor can journal every step
  result and also snapshot the memory of the workflow's body when a policy says so. Recovery restores
  the newest snapshot and lets steps that finished after it return their journalled result; with no
  snapshot it runs the body again from the top with every finished step returning at once (the owner's
  "previous steps that succeed will just carry state forward"). Pause, resume and fork are snapshot,
  restore and clone. The snapshot cadence is the policy the owner expects to tune.
- The body is ordinary code that awaits steps, so loops and fan-out need nothing special. A step is a
  function call with a journal key; it may run more than once and is recorded once (the first commit
  wins, fenced by the attempt and epoch the protocol already carries).
- A workflow waiting on a step is an idle job, the natural user of hibernate in place (`spot.md`).
- Cron is a trigger entry in the replicated log. Each firing has an id derived from the schedule and
  the scheduled time, so firing at least once still starts one run.

## Comparators

The same role `runsc` has for the runtime: comparator only, measured on the same machine in the same
run. Valkey for Dict, Lock and Counter; Redpanda or NATS JetStream for Ring and Queue; Temporal for
the cost of a workflow step.

## Reading: the configuration space for Dict and Counter

Asked by the owner in the second round. Since the fourth round the knob is spelled
`consistency='regional'` (the default) or `consistency='global'` (the fourth round spelled it
`consensus`, the sixth settled on `consistency`); earlier quotes call the second one
`consistency='strong'`. Three choices, of which two are real:

| choice | options |
|---|---|
| who takes writes inside one region | one leader per object, or any replica with merging |
| who takes writes across regions | one home leader for the world, or a leader in each region with merging between regions |
| when a write is acknowledged | leader memory or quorum (already decided, and independent of the other two) |

- Inside a region, one leader per object. Its order is the truth, so a second connection reads what
  the first wrote, and nothing is ever merged. Merging inside a region only buys writes beyond what
  one leader can take, and the answer to that is splitting keys across leaders.
- Across regions is where the knob lives. `global`: one home leader; other regions send their writes
  to it and pay wide-area latency; transactions and read-write locks are possible. Default: a leader
  per region, each ordering its own region's writes at local speed, regions exchanging operations
  afterwards and merging them.
- So with one region there is no difference in implementation between the two settings. The difference
  appears with the second region.
- What merging costs differs by type. Two regions writing one Dict key at once: last writer wins and
  the other write is gone. A Counter loses nothing: each region keeps its own tally and the total is
  the sum, so the default Counter is exact once the regions have talked. `global` on a Counter is for
  a bound (never below zero), compare-and-set, or a total that is exact right now.

## Reading: data services as jobs

Asked by the owner in the second round. It makes sense for the data plane and not for the control
log.

- For it: one path for placement, health, quota, metering and upgrades. A ring leader on a draining
  worker is moved by the same transparent move every job gets, so leader handover stops being a
  second mechanism. A tenant's leader in its own sandbox is isolated and metered like any job. And the
  platform's own services become its hardest steady guest workload, with the cost of running them
  inside a sandbox on the scoreboard beside native Linux and `runsc`.
- Against, where it bites: the control plane's own groups (the request log, membership, placement)
  are what place jobs, so they cannot be jobs they place, and neither can anything those groups need
  in order to run a job (the list of jobs to wake when a future resolves, for one). User-facing locks,
  futures and `global` objects are a separate case: on their own groups of the log library they could
  be hosted as jobs too (Open 5). And a leader inside a warden pays the warden's network stack and
  trap cost on every message; whether that is acceptable at a million messages a second is a
  measurement, and the number is one the runtime has to bring down anyway.
- Either way a leader sits on capacity that cannot be reclaimed (the owner's idea names `on-demand`),
  which answers the earlier question of a ring leader on a spot worker.

With the owner's runtimes idea (third round) the picture changes. A job would have a runtime beside its
kind: `rvisor` (a warden), `vm`, `bare` (a plain process the worker supervises). Kind says what the
control plane does with the job; runtime says what isolates it.

- A data service as a `bare` job on on-demand capacity pays no warden cost and does not wait for the
  warden to host a network server: the worker already knows how to spawn and watch a process. Placement,
  health, quota, metering and rollout are still reused.
- What `bare` gives up is everything the warden provides: snapshot, clone and the transparent move. So
  a `bare` ring leader on a worker being drained hands over through its own replication, which it needs
  anyway for quorum acknowledgement.
- `bare` has no isolation, so it is for first-party services (and for an operator's own trusted code on
  their own fleet), never for a tenant's code on shared workers.
- `vm` has a second customer: the GPU swath's landscape note already records providers adding VM
  sandboxes beside gVisor ones, and a VM with the native driver sidesteps device proxying.
- When a runtime field exists, the root guide's sentence that every job runs as one sandbox becomes true
  only of `runtime='rvisor'`.

## Reading: the SDK's object hierarchy

For the owner's judgment. What is on main today is already a mix: `Sandbox.create(...)` at the top
level, and an `App` with `app.sandbox()`, `app.function()` and `with app.run():`, which tracks what it
started.

What an app object is for, whichever way it is spelled: the unit that is deployed and versioned
together; the owner whose end collects ephemeral objects; a namespace for names; the grouping a
dashboard, logs and billing show; and the registry that lets a CLI find decorated functions by
importing a module.

| shape | for | against |
|---|---|---|
| Modal's: `app = rvisor.App("etl")`, `@app.function()`; data objects found by name at the top level | one visible unit of deploy, lifetime and grouping; no hidden state | a line of ceremony in every file; the app has to be imported across modules; two worlds, since data objects do not hang off it |
| flat: `@rvisor.Function()`, `rvisor.Queue()`, with the app implied by the project or script | least to type; the owner's own sketches read this way | hidden "which app am I in"; awkward in libraries and tests; the deploy unit has to be inferred |
| everything under the app: `app.Function()`, `app.Dict("x")` | one world; ownership of ephemeral objects is obvious | names are app-scoped, so sharing across apps needs a second spelling |

Decided in the fourth round: both, with a meaning to the difference. A named `rvisor.App("name")` is
what gets deployed and kept; a flat `rvisor.Function()` or `rvisor.Queue()` with no app is ephemeral
and belongs to the run that made it. (Claude had proposed the flat spellings as calls on a default app
named after the project; the owner's version, where flat means ephemeral, replaces that.)

## Reading: the SDK edge, and what gRPC would buy

What exists on main: the API speaks HTTP/1.1 with JSON, with a hand-written server in
`rvisor-infra-api` and hand-written clients in `rvisor-sdk` and the Python SDK. Between the API, the
log, the scheduler and the workers go fixed-layout records in versioned frames (`rvisor-protocol`).
Inside a machine it is shared-memory rings. The workspace has seven external crates, no async runtime
and no proc-macros. Nothing streams to a client yet; exec is a planned `POST`.

gRPC would bring two things: many long-lived two-way streams multiplexed on one connection with flow
control (exec with a terminal, log tails, Ring fetches), and types and client stubs generated for many
languages from one schema, with deadlines and cancellation carried for free. It would cost the first
async runtime and the first proc-macros in the workspace (tonic, prost, hyper, tokio), a heavy Python
dependency, an API that `curl` cannot call, and one that a browser cannot call without a translating
proxy, which matters for dashboards. It would do nothing for the hot path, the in-sandbox path or the
data plane's throughput, which want fixed records and batches.

Alternatives, not exclusive:

- Stay on HTTP and JSON for calls; server-sent events or chunked responses for one-way streams (logs,
  events); WebSocket for two-way ones (exec). All of it can be written by hand as the rest has been, and
  browsers and `curl` speak it.
- The data plane from outside a sandbox (Ring and Queue appends and fetches) on the binary frames
  `rvisor-protocol` already has, since it wants batches and no parsing.
- One schema source with a generator for the other languages: either read `rvisor-protocol`, or write
  `.proto` files purely as the schema language with JSON on the wire (the Connect protocol does this
  and keeps `curl` working), without adopting gRPC.

Claude's lean was no gRPC, with HTTP and JSON kept at the edge. The owner decided otherwise on the
part that matters (fourth round): the SDKs and the services speak binary, and JSON is confined to a
separate `/v1/frontend/*` surface for display, which also answers the `curl` and browser objections.
What remains is which binary protocol. The owner's starting position is gRPC everywhere unless
something more compact does better; the project's own frames are that candidate (fixed-layout records,
no field tags, no HTTP/2 framing, already carrying the version rules), at the price of writing the
generator and the stream multiplexing ourselves. Issue 98 has the devex and control leads measure
gRPC against the frames, with today's JSON as the baseline, in an eval workspace outside the main one.

One correction to the owner's premise: the control path between services is already binary
(`rvisor-protocol` frames, the volume service's `RVVM`, the pager's `RVPG`). JSON is at the SDK edge,
and in the registry's HTTP interface.
- Timing: the runtime cannot host a network server yet. So the data services are built as ordinary
  static Linux binaries with a small syscall footprint, run natively in the local stack now, and are
  moved into jobs when the warden can run them. That makes "as a job" a way of deploying them, not a
  rewrite.

## Reading: the word for the knob

Settled by the owner as `consistency` (sixth round). The argument, for the record:
`consensus='regional'|'global'` names the mechanism: where one order is agreed. `consistency=`
names what a caller gets. Claude's mild preference was `consistency`, for three reasons: callers reason
about what they will read, not about groups; it is the word DynamoDB, Cosmos and Spanner users will
search for, and the owner renamed `general` to `on-demand` on that argument; and a default object
acknowledges from one leader's memory, so no consensus round happens on its writes at all. Either word
is accurate about regional against global.

## Reading: forcing consistency on one operation

The object's setting fixes how writes are ordered, so it bounds what any single operation can get. A
single operation can only ask for less, or pay to see more:

- On a `global` object a read may ask for less: answer from the local region's copy without going to
  the home leader. Fast, possibly stale. This is the useful one (Spanner's stale reads, Cosmos's
  per-request weakening).
- On a `regional` object a read may pay to see more: ask every region and merge before answering. It
  costs a wide-area round trip and it fails or times out when a region cannot be reached, which is the
  owner's "partition yourself on timeout", and is the point. It still is not a transaction: a write
  already in flight elsewhere can land afterwards, and it gives a Dict no compare-and-set.
- Nothing a single write can ask for turns a `regional` object into a `global` one; that needs every
  write to go through one order.

Claude's lean: the setting is per object; reads on `global` objects take a `stale_ok`; the pay-to-see
read on `regional` objects waits until somebody needs it.

## Open

1. Whether reads on `global` objects get `stale_ok`.
2. Settled by measurement (issue 98, devex lead, pull request 151, 2026-11-29; the repo's
   `crates/rvisor-sdk/eval/edge-proto/BENCHMARKS.md`; one x86-64 host under WSL2, three trials): the
   project's own frames, `RVRP`. It and gRPC (tonic, grpcio) both pass one suite of eleven properties
   in Rust and Python (multiplexing without head-of-line blocking, per-stream flow control,
   deadlines, cancellation, truncation detected, half-close, keepalive, drain, a size limit, auth
   over TLS 1.3, version negotiation). `RVRP` then costs 34 to 36 us of CPU per multiplexed call
   against 118 to 155, streams 4 to 6 times faster from Python, builds in half the time, adds no
   procedural macro and no native Python wheel (0 against 20 MiB). Against it: a list of 100 is 2.1
   times larger than protobuf's, about four thousand lines of transport and generator are now the
   project's to keep correct (two transport bugs were found during the evaluation), and no gRPC
   tooling sits in front of it. It has a production home in the shared tier since pull request 185
   (merged 2026-11-29): the crate `rvisor-rpc`, a name the devex lead proposed and the owner let
   stand (tenth round). Not settled: one framing with the data swath's `RVDT`. The devex lead's benchmark
   (`crates/rvisor-rpc/BENCHMARKS.md`) has `RVRP` 4 to 8% slower than a bare blocking `RVDT` loop on
   one stream, about 60 us slower through the multiplexed client at one request in flight, and 3.3
   times the throughput with sixteen streams on one connection; the data lead decides with its own
   service.
3. What "admin" is for `runtime='bare'`. Claude's reading: a role on the fleet operator's API key.
4. The placement scope the owner raised under locks (a VPC or subnet primitive for putting sandboxes
   in one region, data centre or zone). It would also let a job ask to sit beside the data objects it
   opens, which is what makes the same-worker ring reachable on purpose.
5. Whether user-facing locks, futures and globally consistent objects share the control plane's
   replicated groups or get groups of their own. Their own groups keep tenant load off the scheduler's
   log and could themselves run as jobs; sharing is less machinery.
6. Image builds beyond the reservation: whether a build is its own job kind or a workflow with a
   snapshot per step (the owner leans to the second), and what a step's cache key covers.
7. Decided (owner, 2026-11-29, tenth round): a service is spelled as one `@app.server(...)` decorator
   on the app, every setting in it, as Modal's Servers are. Left to the devex lead inside that:
   whether it decorates a class with a start hook (Modal's form) or a function whose body starts the
   server, the names of the settings, and what `rvisor.App(...)` passes down as defaults.
8. Settled by measurement (issue 101, 2026-11-29): the shared proxy passes TLS through and holds no
   tenant's key or plaintext; a pool that needs per-request balancing gets a router of its own inside
   the tenant's boundary. See "Reading: a service", item 1 of the costs.
9. Decided (owner, 2026-11-29, tenth round): a server is authenticated by default, as Modal's newer
   servers are (its older web functions are public by default). Open inside it: what a token is (a
   key of the tenant's workspace, as at Modal, or one per server), who checks it (the shared proxy
   cannot read a request it passes through encrypted, so the check sits with the pool's router or the
   warden's TLS end), and what a refused request costs when the pool is at zero.
10. The registered domain that carries tenants' services, apart from the API's. Needs the owner.
    Every service gets a generated name under it (tenth round), so it is needed before the first
    public URL, and not before: the local stack and the tests take the domain as configuration.
