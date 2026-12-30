---
title: "Operations & Security"
---

## Running the Controller

```bash
# Start the Rise backend (includes the Kubernetes deployment controller)
rise backend server
```

The controller will:
1. Connect to Kubernetes using configured kubeconfig or in-cluster credentials
2. Start the webhook server (sync and finalize endpoints) on a separate internal port
3. Metacontroller periodically calls these webhooks to reconcile each `RiseProject` resource, creating/updating child resources (namespaces, deployments, services, etc.) based on the desired state returned by the sync webhook

## Required RBAC Permissions

With Metacontroller, Rise itself only needs minimal permissions. Metacontroller handles the broad resource management (namespaces, deployments, services, secrets, ingresses, etc.) through its own RBAC.

Rise's ClusterRole:

```yaml
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata:
  name: rise-controller
rules:
  # RiseProject CRD lifecycle management
  - apiGroups: ["rise.dev"]
    resources: ["riseprojects"]
    verbs: ["get", "list", "watch", "create", "update", "patch", "delete"]
  # Pod read access for health checks in sync webhook and log streaming
  - apiGroups: [""]
    resources: ["pods"]
    verbs: ["get", "list", "watch"]
  # Pod logs for the log streaming endpoint
  - apiGroups: [""]
    resources: ["pods/log"]
    verbs: ["get"]
  # Events for monitoring pod errors in sync webhook
  - apiGroups: [""]
    resources: ["events"]
    verbs: ["get", "list", "watch"]
  # EndpointSlices for backend service routing (applied directly via kube-rs)
  - apiGroups: ["discovery.k8s.io"]
    resources: ["endpointslices"]
    verbs: ["get", "patch"]
```

Metacontroller manages the child resources (namespaces, secrets, service
accounts, deployments, services, ingresses, network policies) through its own
ClusterRole. The chart's bundled Metacontroller (`metacontroller.install: true`)
gets `metacontroller-operator.clusterRole.rules` from `values.yaml`: its own
controller configuration reads and revision records, read-only CRD discovery,
a finalizer patch on `rise-project-controller`, `riseprojects` with their `status`
and `finalizers` subresources, those seven child kinds, and event writes. The
rules are cluster-wide, since child
namespaces are created on demand, so Metacontroller can read every Secret in
the cluster. When you run Metacontroller yourself, grant it the same rules
rather than its upstream default, which allows every verb on every resource.

## Troubleshooting

**Permission errors**:
```
Error: Forbidden (403): riseprojects.rise.dev is forbidden
```
- Verify Rise's service account has the required RBAC permissions (RiseProject CRD, pods, pod logs, events)
- Check `kubectl auth can-i` for each required verb/resource
- If child resources (deployments, services, etc.) fail to be created, check Metacontroller's RBAC permissions instead

**Connection errors**:
```
Error: Failed to connect to Kubernetes API
```
- Verify kubeconfig path is correct
- Check network connectivity to API server
- Ensure credentials are valid

**Image pull failures**:
```
Pod status: ImagePullBackOff
```
- Check secret exists: `kubectl get secret rise-registry-creds -n rise-{project}`
- Verify registry credentials are valid
- Check secret refresh logs in controller output
- Ensure image reference is correct

**Pods not becoming ready**:
- Check pod logs: `kubectl logs -n rise-{project} {pod-name}`
- Check pod events: `kubectl describe pod -n rise-{project} {pod-name}`
- Verify application listens on configured HTTP port
- Check resource limits and node capacity

## Webhook Security

The Metacontroller sync/finalize webhooks are served on a **separate internal port** (default: 3001). No manual setup is needed to authenticate them.

### Defense-in-depth layers

1. **NetworkPolicy** — restricts ingress on the webhook port to pods labelled `app.kubernetes.io/name=metacontroller-operator`. External callers and wrong-namespace pods are blocked before they reach the Rise process.
2. **Caller authentication** — Rise accepts a call that passes either check:
   - **Bearer token.** Rise generates a random token and stores it in the Secret `<fullname>-webhook-token` in the release namespace. The `CompositeController` references that Secret, so Metacontroller sends the token with every call. This works regardless of how the cluster network routes the call.
   - **Pod IP.** Without a valid token, the TCP source IP must belong to a live metacontroller pod, looked up through the Kubernetes API (cached for 15 seconds). If the API is unreachable, the stale cache is used with a warning; if no cache exists yet, the request is rejected with `503`. This check fails when the network rewrites source addresses (SNAT), which some clusters do for Service traffic between nodes.

A call that passes neither is answered with `403`, and Rise logs the source IP it saw together with the metacontroller pod IPs it expected.

### Webhook token

Metacontroller does not start the Rise controller until the token Secret exists, so on a first install or the upgrade that introduces the token, reconciliation waits for the new Rise pod and then resumes on its own.

- **Upgrade the CRDs:** Helm never upgrades CRDs, so a release first installed with Metacontroller older than 4.16 (Rise 0.22 and earlier) keeps CRDs that cannot reference the token. The upgrade still works, but Rise relies on the pod-IP check until you apply the new CRDs and upgrade again:

  ```bash
  # Use the metacontroller-helm version listed in the Rise chart's Chart.yaml
  helm show crds oci://ghcr.io/metacontroller/metacontroller-helm --version <version> \
    | kubectl apply --server-side --force-conflicts -f -
  helm upgrade ...  # Same command as before
  ```
- **Bring your own token:** create a Secret in the release namespace with a `token` key of at least 32 characters, and set `metacontroller.webhookToken.existingSecret` to its name. Rise then only reads the Secret, and the chart does not grant it `create` on Secrets in that namespace. Create the Secret first: until it exists, Rise logs an error and Metacontroller does not reconcile projects.
- **Rotate:** Metacontroller reads the token when it starts the controller, so update the Secret and then restart the Metacontroller pod. Rise picks up the new token within a minute.
- **Uninstall:** `helm uninstall` leaves a Secret that Rise created behind, because it is not part of the release.

### In-transit confidentiality

The webhook speaks plain HTTP. The layers above address *who can call* the webhook, but not *traffic sniffing* by a compromised pod with `NET_RAW` capability or a node-level attacker. The request carries the webhook token, and the response can include Kubernetes `Secret` resources (image pull credentials), so confidentiality of that traffic matters.

In most managed clusters (EKS, GKE, AKS) this is covered by node-level or CNI-level encryption. On bare-metal or on-prem clusters with an unencrypted CNI (e.g. plain VXLAN Flannel), you should either enable CNI encryption (WireGuard mode in Cilium/Calico, IPsec in Flannel) or deploy a service mesh with mTLS (Istio, Linkerd) to cover this gap.

A future alternative would be serving port 3001 over HTTPS directly, which would require a TLS certificate for the webhook service (e.g. issued by cert-manager) and the CA bundle injected into the `CompositeController` so Metacontroller can verify the server. This is not currently implemented.

### Configuration

When `metacontroller.enabled: true`, the Helm chart automatically injects the metacontroller pod namespace into the Rise config via the `RISE_METACONTROLLER_POD_NAMESPACE` environment variable, and the token Secret via `RISE_METACONTROLLER_WEBHOOK_TOKEN_SECRET` and `RISE_METACONTROLLER_WEBHOOK_TOKEN_CREATE`. No manual configuration is needed.

If you supply the Rise config directly, set:

```yaml
deployment_controller:
  type: kubernetes
  metacontroller_webhook_port: 3001  # Default
  metacontroller_pod_namespace: "metacontroller"  # Namespace where metacontroller pods run
  # Optional — "<namespace>/<name>" of the webhook token Secret. Your CompositeController
  # must reference it, and Rise needs `get` on it.
  # metacontroller_webhook_token_secret: "rise/rise-webhook-token"
  # Optional — set to false to manage that Secret yourself. By default Rise creates it
  # when missing, which needs `create` on Secrets in that namespace.
  # metacontroller_webhook_token_create: true
  # Optional — defaults to "app.kubernetes.io/name=metacontroller-operator"
  # metacontroller_pod_label_selector: "app.kubernetes.io/name=metacontroller-operator"
```

### Development mode

When `metacontroller_pod_namespace` is absent (or empty), pod-IP validation is skipped, and with it all webhook authentication. Rise logs a startup warning and allows all webhook requests. This is intended for local development where Rise runs on the host outside the cluster. The server refuses to start without a namespace in any run mode other than `development`.

### Bring-your-own Metacontroller

When you manage the Metacontroller operator yourself (i.e. `metacontroller.install: false`), set `metacontroller.namespace` to the namespace where your operator runs so the NetworkPolicy and pod-IP validation both target the correct pods.

```yaml
# Helm values
metacontroller:
  enabled: true
  install: false                  # Do not install the operator subchart
  namespace: "my-metacontroller"  # Namespace where your operator runs
```

Your Metacontroller needs `get` on the token Secret. Sending the token requires Metacontroller 4.16 or newer; with an older one, Rise relies on the pod-IP check alone. If you render the chart without cluster access (Argo CD, `helm template`), also set `metacontroller.webhookToken.enabled: false` for an older Metacontroller.
