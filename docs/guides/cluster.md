# Clustering: Docker Swarm and Kubernetes

One RXH instance is a single point of failure and has the CPUs of one
machine. Run several replicas behind one address instead, and let them share
their state through [`[cluster]`](../configuration.md#cluster-state-shared-between-instances):

- a client gets one rate limit for the whole cluster, not one per replica;
- a backend that fails on one replica is avoided by all of them.

Each replica sends what changed on it to the others every `interval`
(1 second by default), over UDP, signed with a shared secret. There is no
leader: a replica that cannot be reached misses some state and nothing else.
The peers are found by DNS, so the same configuration works for any number
of replicas.

The examples below run three replicas of RXH in front of an application
called `web` that listens on port 8080.

## Docker Swarm

In Swarm, `tasks.SERVICE` resolves to the address of every running task of
a service. In a stack the service is named `STACK_SERVICE`: deployed with
`docker stack deploy -c stack.yaml rxh`, the service `proxy` below is
`rxh_proxy`, and its replicas are `tasks.rxh_proxy`.

`rxh.toml`:

```toml
[cluster]
peers = ["tasks.rxh_proxy:7946"]
secret = "{file./run/secrets/rxh_cluster}"

[upstream.web]
backends = []
# Every task of the application, the same list on every replica.
dynamic = { a = "tasks.rxh_web:8080", refresh = "10s", versions = ["ipv4"] }
passive = { max_fails = 3, fail_duration = "30s" }

[[server]]
listen = "0.0.0.0:80"
forward = "@web"
rate_limit = { rate = 50, burst = 100 }
```

`stack.yaml`:

```yaml
services:
  proxy:
    image: ghcr.io/loseardes77/rxh:0.3
    deploy:
      mode: global          # one replica per node
    ports:
      # Host mode keeps the client address; through the routing mesh
      # (the default, `mode: ingress`) every request comes from the mesh
      # and all clients would share one rate limit.
      - target: 80
        published: 80
        mode: host
    configs:
      - source: rxh
        target: /etc/rxh/rxh.toml
    secrets:
      - source: cluster
        target: rxh_cluster
        uid: "65532"        # the user of the image
        mode: 0400
    networks: [edge]
  web:
    image: my-app
    deploy:
      replicas: 3
    networks: [edge]

networks:
  edge:
    driver: overlay
    driver_opts:
      encrypted: "true"     # the cluster messages are signed, not encrypted

configs:
  rxh:
    file: ./rxh.toml

secrets:
  cluster:
    file: ./cluster-secret  # at least 16 characters
```

```sh
openssl rand -hex 32 > cluster-secret
docker stack deploy -c stack.yaml rxh
docker service logs rxh_proxy | grep Cluster
```

Each replica logs `Cluster => Listening on udp://0.0.0.0:7946`, then the
peer addresses it found. Port 7946 stays on the overlay network: it is not
published.

## Kubernetes

In Kubernetes a headless Service (`clusterIP: None`) resolves to the address
of every pod it selects. `publishNotReadyAddresses` lets the replicas find
each other while they start.

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: rxh-cluster
stringData:
  secret: "change me: at least 16 characters, the output of openssl rand -hex 32"
---
apiVersion: v1
kind: ConfigMap
metadata:
  name: rxh
data:
  rxh.toml: |
    [cluster]
    # Short names resolve in the namespace of the pod.
    peers = ["rxh-peers:7946"]
    secret = "{env.RXH_CLUSTER_SECRET}"

    [upstream.web]
    backends = []
    dynamic = { a = "web-pods:8080", refresh = "10s", versions = ["ipv4"] }
    passive = { max_fails = 3, fail_duration = "30s" }

    [[server]]
    listen = "0.0.0.0:80"
    forward = "@web"
    rate_limit = { rate = 50, burst = 100 }
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: rxh
spec:
  replicas: 3
  selector:
    matchLabels:
      app: rxh
  template:
    metadata:
      labels:
        app: rxh
    spec:
      containers:
        - name: rxh
          image: ghcr.io/loseardes77/rxh:0.3
          ports:
            - name: http
              containerPort: 80
            - name: cluster
              containerPort: 7946
              protocol: UDP
          env:
            - name: RXH_CLUSTER_SECRET
              valueFrom:
                secretKeyRef:
                  name: rxh-cluster
                  key: secret
          volumeMounts:
            - name: config
              mountPath: /etc/rxh
          readinessProbe:
            tcpSocket:
              port: http
      volumes:
        - name: config
          configMap:
            name: rxh
---
# The replicas of rxh, for each other.
apiVersion: v1
kind: Service
metadata:
  name: rxh-peers
spec:
  clusterIP: None
  publishNotReadyAddresses: true
  selector:
    app: rxh
  ports:
    - name: cluster
      port: 7946
      protocol: UDP
---
# The pods of the application, for rxh.
apiVersion: v1
kind: Service
metadata:
  name: web-pods
spec:
  clusterIP: None
  selector:
    app: web
  ports:
    - port: 8080
---
# The address clients connect to.
apiVersion: v1
kind: Service
metadata:
  name: rxh
spec:
  type: LoadBalancer
  # Keeps the client address, so each client gets its own rate limit.
  externalTrafficPolicy: Local
  selector:
    app: rxh
  ports:
    - name: http
      port: 80
      targetPort: http
```

```sh
kubectl apply -f rxh.yaml
kubectl logs deploy/rxh | grep Cluster
```

A NetworkPolicy that lets only the `app: rxh` pods reach UDP port 7946
keeps the messages away from other workloads.

## What is shared and what is not

Shared: the tokens of every `rate_limit` (on servers and `match` entries)
and the passive health failures of every pool. Not shared: active health
checks (each replica checks for itself), drain and maintenance states set
with `rxh upstream` (set them on each replica), circuit breakers and the
response cache. The `cookie` and hashing policies pick the same backend on
every replica without sharing anything. The details are in
[`[cluster]`](../configuration.md#cluster-state-shared-between-instances).

All replicas must run the same configuration: a rate limit or a pool is
matched between replicas by its name (or, for a server without `name`, its
position in the file).
