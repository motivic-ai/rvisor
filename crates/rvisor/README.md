# rvisor CLI

## Local service router

On Linux, `rvisor local up --worker real --edge` starts a service router alongside the scheduler, API and worker. Build the sibling binaries and the usual local guest fixtures first. The edge needs CAP_NET_ADMIN, a working loopback interface, `/dev/net/tun` and `ip`. To run in a private network namespace:

```sh
state=$(mktemp -d)
unshare -Urn sh -c 'ip link set lo up && exec rvisor local up --worker real --edge --state-dir "$1" --env-file "$1/stack.env"' sh "$state"
```

The banner shows the HTTP listener, service ID and TUN name, and `--env-file` records them as `RVISOR_EDGE_URL`, `RVISOR_EDGE_SERVICE_ID` and `RVISOR_EDGE_TUN`. Clients reach the loopback listener from the stack's network namespace. Each namespace has one route for the sandbox prefix. Run simultaneous edge stacks in separate network namespaces, each with its own state directory.

The service ID defaults to `default`. Select a different service with `--edge-service-id <ID>`. The router token is scoped to this service and the local API's default tenant (1), or the tenant selected with `--net-tenant`. If you omit an API key, the stack creates `api.key` in the state directory and reports its path. The tunnel key and the router's scoped token are mode-0600 files in a private temporary directory: the stack removes the token as soon as the router is ready and the directory when startup ends. `--env-file` holds literal `KEY=value` lines, not shell syntax.

Use the API to register an ingress hostname for a replica pool with that service ID and tenant. Each member needs its sandbox job ID and its data-plane IPv6 endpoint, including the listening port. Send the request to the edge listener with the registered hostname in the HTTP Host header. The pool's configured service authentication applies.

The edge writes `rvisor-infra-edge.out` and `rvisor-infra-edge.err` in the state directory, or in `--log-dir` when supplied. Stopping the foreground stack reaps the edge and removes its device and route.
