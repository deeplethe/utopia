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
