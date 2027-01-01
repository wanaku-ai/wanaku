---
title: Deploy Wanaku on Kubernetes and OpenShift
description: Deploy Wanaku on Kubernetes or OpenShift with a ConfigMap, a Secret, a Deployment, and a Service, or use the Wanaku Operator for production.
---

# Deploy Wanaku on Kubernetes and OpenShift

The container and systemd setups are for evaluation and small installations. For a full production system, use the Wanaku Operator. The manifests on this page show a plain `Deployment` for a small installation.

## Use the Wanaku Operator

The operator is part of the [wanaku-barn](https://github.com/wanaku-ai/wanaku-barn) repository. The operator deploys the Wanaku server and its related components from custom resources. It creates the deployments, services, configuration, secrets, routes or ingress, and RBAC resources.

Read these guides to install it:

- [Kubernetes Operator Guide](https://github.com/wanaku-ai/wanaku-barn/blob/main/docs/operate/operator.md): the custom resources and how to deploy them.
- [Wanaku Operator on OperatorHub](https://github.com/wanaku-ai/wanaku-barn/blob/main/docs/operate/operator-olm.md): installation with the Operator Lifecycle Manager (OLM) on OpenShift or OKD.

## Deploy with plain manifests

**ConfigMap:**

```yaml
apiVersion: v1
kind: ConfigMap
metadata:
  name: wanaku-config
data:
  wanaku.yaml: |
    forwards:
      - name: "upstream-mcp"
        address: "http://upstream:8080/mcp"
        credential_bindings:
          discovery: upstream-token
          invocation: upstream-token
    bindings:
      - id: upstream-token
        forward_id: upstream-mcp
        origin: "http://upstream:8080"
        mechanism:
          type: bearer
        secret_refs:
          - "env:UPSTREAM_TOKEN"
        allowed_purposes:
          - discovery
          - invocation
```

The working directory of the image is `/etc/wanaku`, so the server reads `/etc/wanaku/wanaku.yaml` without a command-line argument.

**Secret:**

Each `env:` reference in `wanaku.yaml` reads an environment variable of the server process. Put the values in a Secret and pass them as environment variables:

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: wanaku-secrets
type: Opaque
stringData:
  UPSTREAM_TOKEN: "<token>"
```

**Deployment:**

```yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: wanaku-server
spec:
  replicas: 1  # File snapshots support one writer. Do not share this volume across replicas.
  selector:
    matchLabels:
      app: wanaku-server
  template:
    metadata:
      labels:
        app: wanaku-server
    spec:
      securityContext:
        fsGroup: 0  # Plain Kubernetes only. Remove on OpenShift, which assigns its own fsGroup.
      containers:
      - name: wanaku
        image: quay.io/wanaku/wanaku-server:0.3.0
        ports:
        - name: management
          containerPort: 8080
        - name: mcp
          containerPort: 8081
        env:
        - name: WANAKU_AUTH_BOUNDARY
          value: trusted_proxy
        - name: WANAKU_CORS_ORIGIN
          value: https://wanaku-admin.example.com
        # No proxy serves these listeners, so they stay on the pod loopback interface.
        - name: WANAKU_INFERENCE_LISTEN
          value: "127.0.0.1:8083"
        - name: WANAKU_A2A_LISTEN
          value: "127.0.0.1:8084"
        envFrom:
        - secretRef:
            name: wanaku-secrets
        volumeMounts:
        - name: config
          mountPath: /etc/wanaku
        - name: data
          mountPath: /data/registry
      volumes:
      - name: config
        configMap:
          name: wanaku-config
      - name: data
        persistentVolumeClaim:
          claimName: wanaku-registry
```

The image binds the listeners to all interfaces, so the server does not start without `WANAKU_AUTH_BOUNDARY`. The value `trusted_proxy` declares that only authenticating proxies can connect. The NetworkPolicy below enforces this. Set `WANAKU_CORS_ORIGIN` to the origin of your admin UI. For a development cluster without a proxy, use `public_unauthenticated_dev` instead.

The image sets `WANAKU_PERSIST_PATH=/data/registry`, and file persistence is on by default. The Deployment does not set these values again.

The image runs as user `1001` in group `0`. A new PersistentVolume on plain Kubernetes is often owned by `root` and is not writable by group `0`. The `fsGroup: 0` setting makes Kubernetes give group `0` write access to the volume. Without it, the first registry write can fail with a permission error.

**Service:**

The Service below makes the MCP listener available inside the cluster. It does not expose the management API, because the management API has no authentication. To expose Wanaku outside the cluster, put an authenticating proxy in front of it. See [Authentication with oauth2-proxy](authentication.md).

```yaml
apiVersion: v1
kind: Service
metadata:
  name: wanaku-server
spec:
  type: ClusterIP
  selector:
    app: wanaku-server
  ports:
  - name: mcp
    port: 8081
    targetPort: mcp
```

The MCP proxy uses `http://wanaku-server:8081` as its upstream. Clients, also clients in the cluster, connect to the proxy. If you run a management proxy, add port `8080` to this Service after you apply the NetworkPolicy. Do not add a route, an ingress, or a LoadBalancer for the Wanaku Service.

### Restrict access to the proxies

This NetworkPolicy permits each proxy to connect only to its own listener. It blocks all other pods. Change the labels to the labels of your proxy pods:

```yaml
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: wanaku-server
spec:
  podSelector:
    matchLabels:
      app: wanaku-server
  policyTypes: [Ingress]
  ingress:
  - from:
    - podSelector:
        matchLabels:
          app: oauth2-proxy-mgmt
    ports:
    - protocol: TCP
      port: 8080
  - from:
    - podSelector:
        matchLabels:
          app: oauth2-proxy-mcp
    ports:
    - protocol: TCP
      port: 8081
```

The cluster network plugin must support network policies. Without this support, Kubernetes accepts the policy but does not enforce it. Make sure that a pod without these labels cannot connect to ports `8080` and `8081`.

To use the management API or the admin UI from your workstation, forward the port:

```bash
kubectl port-forward deployment/wanaku-server 8080:8080
```

If clients reach the MCP endpoint through an Ingress or a Route, set `WANAKU_MCP_PUBLIC_URL` on the server container to the external base URL, for example `https://wanaku-mcp.apps.example.com`. The admin UI then shows the correct MCP address for each namespace. See [Public MCP URL](../reference/environment-variables.md#public-mcp-url).

To use a custom pipeline, add a `pipeline.yaml` key to the ConfigMap and pass it to the server. The server does not read a pipeline file without this argument:

```yaml
        args: ["--pipeline-config", "/etc/wanaku/pipeline.yaml"]
```

## Next steps

- [Persist registry and revision state](persistence.md): learn the limits of file persistence with replicas.
- [Authentication](authentication.md): put an authenticating proxy in front of the MCP listener.
- [Wanaku configuration file](../reference/wanaku-yaml.md): write the `wanaku.yaml` for the ConfigMap.
