# Utopia Helm chart

This chart is community-maintained. The supported way to run Utopia is still
`docker-compose.yml` at the root of the repo, and this chart follows it: the
image tag defaults to the chart's `appVersion`, which CI keeps equal to the
compose default.

It runs one replica with a `Recreate` rollout on a single `ReadWriteOnce`
volume, because the data directory (original files, full-text index) and the
worker belong to one process. Everything optional is off by default.

## With your own Postgres

You need Postgres 16 or newer with pgvector. Before the first start, create
the owner, the database, the extension and the `utopia_app` runtime role as a
superuser. This is what `docker/init-app-role.sh` does for compose:

```sql
CREATE ROLE utopia LOGIN PASSWORD '<owner password>';
CREATE DATABASE utopia OWNER utopia;
\c utopia
CREATE EXTENSION IF NOT EXISTS vector;
CREATE ROLE utopia_app LOGIN PASSWORD '<app password>';
GRANT CONNECT ON DATABASE utopia TO utopia_app;
```

The migrations run as the owner and grant `utopia_app` the tables it needs,
so the role must exist before the first start. The app then runs as
`utopia_app`, which can append to the audit log but not change it.

```bash
kubectl create secret generic utopia-db \
  --from-literal=database-url='postgres://utopia_app:<app password>@<host>:5432/utopia' \
  --from-literal=migration-url='postgres://utopia:<owner password>@<host>:5432/utopia'
helm install utopia deploy/chart --set database.existingSecret=utopia-db
```

To skip the runtime role, leave out `migration-url` and point `database-url`
at the owner. `database.url` and `database.migrationUrl` also work instead of
a Secret you create, and the chart then writes the Secret itself.

## With CloudNativePG

With the [CloudNativePG](https://cloudnative-pg.io) operator installed, the
chart can create a one-instance cluster with pgvector and `utopia_app`, and
generate its password:

```bash
helm install utopia deploy/chart --set database.mode=cloudnativepg
```

The generated password survives upgrades only through Helm's `lookup`, which
returns nothing under `helm template`, `--dry-run`, Argo CD and Flux. There it
would change on every render, so create the Secret yourself and name it:

```bash
kubectl create secret generic utopia-db-role --type=kubernetes.io/basic-auth \
  --from-literal=username=utopia_app --from-literal=password="$(openssl rand -hex 24)"
helm install utopia deploy/chart --set database.mode=cloudnativepg \
  --set database.cloudnativepg.existingSecret=utopia-db-role
```

The default image is a CloudNativePG `standard` image, which ships pgvector.
If you set `database.cloudnativepg.image`, keep a `-standard-` tag.

## Keys

Without other settings the app keeps its credential key in `secret.key` on the
data volume and its JWT secret in the database, so back up the volume together
with the database. To hold them in Kubernetes instead, set `keys.existingSecret` to
a Secret with the keys `secret-key` and `jwt-secret`.

## Moving from compose

The pod runs as uid 1000, while compose runs the app as root, so a `data`
directory copied from compose is owned by root and the app cannot write to it.
Run `sudo chown -R 1000:1000 data` before copying it, and copy with a tool that
keeps the owner, such as `tar -p` or `rsync -a`. Copy the database with
`pg_dump` and `pg_restore` as usual.

## Reaching it

`kubectl port-forward svc/utopia 1516:80` opens it on http://localhost:1516.
For an Ingress, set `ingress.enabled=true` and `ingress.host`, plus
`ingress.tlsSecretName` for TLS, which also sets `UTOPIA_COOKIE_SECURE=true`.
If TLS ends somewhere else, set `ingress.cookieSecure` to `true` or `false`
yourself. Uploads go up to 100 MB, so the controller
must allow request bodies that large. Other app settings, such as single
sign-on, go in `extraEnv`, with the names from `.env.example`.

## Network policies

`networkPolicy.enabled=true` limits the server pod to the traffic listed in
the values, and with CloudNativePG it also limits the database pods to the
server, each other and the operator. The cluster needs a CNI that enforces
`NetworkPolicy`, such as Calico or Cilium. Without one the policies are
accepted and do nothing.

Out of the box the server can only reach DNS (`kube-dns` in `kube-system`) and
its database, and nothing can reach the server. You add the rest:

- `networkPolicy.ingressFrom`: who may open the HTTP port, usually the
  namespace of your ingress controller. `kubectl port-forward` keeps working
  without it.
- `networkPolicy.databaseTo` and `databasePort`: where your own Postgres is.
  This one is required in external mode. With CloudNativePG the chart knows
  the pods, and only `cloudnativepgOperatorNamespace` matters if the operator
  is not in `cnpg-system`.
- `networkPolicy.dnsTo`: add the node-local address (for example
  `ipBlock: { cidr: 169.254.20.10/32 }`) if you run NodeLocal DNSCache.
- `networkPolicy.extraEgress`: everything else the server calls, such as the
  model and embedding APIs, sources like GitHub or Notion, and an OTLP
  collector. Until you list them, those calls time out.

```yaml
networkPolicy:
  enabled: true
  ingressFrom:
    - namespaceSelector:
        matchLabels: { kubernetes.io/metadata.name: ingress-nginx }
  databaseTo:
    - ipBlock: { cidr: 10.0.0.5/32 }
  extraEgress:
    # Public HTTPS, without the private ranges.
    - to:
        - ipBlock:
            cidr: 0.0.0.0/0
            except: [10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16]
      ports:
        - { protocol: TCP, port: 443 }
    - to:
        - namespaceSelector:
            matchLabels: { kubernetes.io/metadata.name: observability }
      ports:
        - { protocol: TCP, port: 4317 }
```

A plain `NetworkPolicy` matches addresses, not host names, so one API host
cannot be singled out. Also leave out your cluster's pod and service ranges
if they are outside the private ranges above.

## Scheduling and disruptions

`nodeSelector`, `tolerations`, `affinity` and `priorityClassName` go to the
server pod as written. With CloudNativePG,
`database.cloudnativepg.affinity` is the cluster's own `affinity` block, which
takes `nodeSelector`, `tolerations` and `nodeAffinity` for the database pods.

`podDisruptionBudget.enabled=true` adds a budget with `maxUnavailable: 0`.
With one replica there is no gentler choice: a budget that allows one
eviction protects nothing, and this one allows none. So `kubectl drain`, the
cluster autoscaler and node upgrades wait at this pod until you delete it
yourself (`kubectl delete pod` is not an eviction) or turn the budget off.
Turn it on if you want to pick the moment the server restarts, and leave it
off if nodes must drain unattended. Managed node upgrades usually force the
eviction after a timeout anyway.

CloudNativePG keeps a budget for its own pods, so the chart adds none for the
database. With one instance that budget also holds a drain; see
[its documentation](https://cloudnative-pg.io/documentation/current/kubernetes_upgrade/)
for how to move the instance first.

## External Secrets

With the [External Secrets](https://external-secrets.io) operator and a
secret store, the chart can write the Secrets it otherwise expects from you.
You still choose their names through `database.existingSecret` (or
`database.cloudnativepg.existingSecret`) and `keys.existingSecret`, and say
where each value lives in the store:

```yaml
database:
  existingSecret: utopia-db
keys:
  existingSecret: utopia-keys
externalSecrets:
  enabled: true
  secretStoreRef: { kind: ClusterSecretStore, name: vault }
  databaseUrl: { key: prod/utopia, property: database-url }
  migrationUrl: { key: prod/utopia, property: migration-url }
  secretKey: { key: prod/utopia, property: secret-key }
  jwtSecret: { key: prod/utopia, property: jwt-secret }
```

Each entry is an ExternalSecret `remoteRef`, so `version` and the other
fields work too. `databaseUrl` is required in external mode, the rest is
optional. With CloudNativePG, set `externalSecrets.appRolePassword` instead
of the two URLs: the chart wraps it in the basic-auth Secret for
`utopia_app`, which also solves the generated password under GitOps. A
running pod reads a changed value at its next restart.

## Backups

With CloudNativePG and its
[barman-cloud plugin](https://cloudnative-pg.io/plugin-barman-cloud/)
installed, filling `database.cloudnativepg.backup.objectStore` turns on
continuous WAL archiving and a nightly base backup to S3, GCS or Azure Blob:

```yaml
database:
  mode: cloudnativepg
  cloudnativepg:
    backup:
      objectStore:
        destinationPath: s3://my-bucket/utopia
        s3Credentials:
          accessKeyId: { name: utopia-backup, key: access-key-id }
          secretAccessKey: { name: utopia-backup, key: secret-access-key }
```

`objectStore` is the plugin's `ObjectStore` configuration as written, and you
create the credentials Secret it names. `retentionPolicy` (30 days) and
`schedule` (02:00 every night) can be changed. Restoring means starting a new
cluster from the object store, as the plugin's documentation describes. The
chart does not do it for you.

This covers the database only. The server's data volume holds the original
files, the full-text index and, unless you set `keys.existingSecret`, the
`secret.key` that decrypts stored credentials. Nothing in the chart copies
it. Use CSI volume snapshots or a tool like Velero for the `<release>-data`
claim, on a schedule close to the database's, and try a restore of both
before you need one. With your own Postgres, its backups are yours as well.

## Alerts

`alerts.enabled=true` adds a `PrometheusRule` for the
[Prometheus operator](https://prometheus-operator.dev). If your Prometheus
selects rules by label, add it in `alerts.labels`.

| Alert | Fires when | Reads |
| --- | --- | --- |
| `UtopiaNotReady` | the server pod has not been ready for 15 minutes | kube-state-metrics |
| `UtopiaVolumeFilling` | the data or database volume is over 85% full | kubelet |
| `UtopiaJobsWaiting` | the oldest queued job has waited longer than `alerts.oldestWaitSeconds` (one hour) | `utopia.jobs.queue.oldest_wait` |
| `UtopiaJobsFailing` | over 20% of background jobs end as `failed` | `utopia.jobs.completed` |
| `UtopiaModelCallsFailing` | over 20% of model calls end in an error | `utopia.llm.call.duration` |

The last three need the server's own metrics, which it sends over OTLP once
`OTEL_EXPORTER_OTLP_ENDPOINT` is set in `extraEnv`. The rules use the names
Prometheus gives them by default: dots become underscores and the unit and
type are added, so `utopia.jobs.queue.oldest_wait` in seconds is
`utopia_jobs_queue_oldest_wait_seconds` and the counter
`utopia.jobs.completed` is `utopia_jobs_completed_total`. If your collector
keeps the dots or drops the suffixes, these three stay silent. They also do
not tell two installs apart, because the server's metrics carry no namespace
label of their own. A long first migration can trip `UtopiaNotReady`, and a
bulk import can trip `UtopiaJobsWaiting`, so raise the threshold or silence
them for those.
