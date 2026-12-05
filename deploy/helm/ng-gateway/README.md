# NG Gateway Helm Chart

This Helm chart deploys NG Gateway on a Kubernetes cluster.

## Prerequisites

- Kubernetes 1.19+
- Helm 3.0+
- PV provisioner support in the underlying infrastructure (if using persistent storage)

## Installation

The default ephemeral Pod initializes its own new `emptyDir` through an init container. To provision a **new persistent data claim**, submit the installation Job and wait for its schema transaction before starting the single Gateway replica:

```bash
helm install my-gateway ./ng-gateway -f my-values.yaml --set global.storageClass=local-storage --set gateway.initializeEmpty=true --wait --wait-for-jobs
helm upgrade my-gateway ./ng-gateway --reuse-values --set gateway.initializeEmpty=false --wait
```

Use your actual storage class. The provisioning release keeps the Gateway at zero replicas so even a ReadWriteOncePod claim can be mounted by the installation Job. For an existing installation, use the ordinary install or upgrade with `gateway.initializeEmpty=false`. The first ready Gateway generates the private one-time administrator credential in the database's identity directory.

### Add the Helm repository (if applicable)

```bash
helm repo add ng https://charts.ng.com
helm repo update
```

### Install the chart

```bash
# Install with default values
helm install my-gateway ./ng-gateway

# Install with custom values
helm install my-gateway ./ng-gateway -f my-values.yaml

# Install with custom values and set parameters
helm install my-gateway ./ng-gateway \
  --set gateway.image.tag=0.0.0-boot \
  --set gateway.service.type=NodePort
```

## Observability（One-click：Prometheus Operator + Grafana）

本 Chart 支持“一键输出可观测资源”（不负责安装 Prometheus/Grafana 本体）：

- Prometheus Operator CRDs（`monitoring.coreos.com/v1`）：
  - `ServiceMonitor`（默认启用）
  - `PodMonitor`（默认关闭，避免重复抓取）
  - `PrometheusRule`（默认启用）
- Grafana sidecar dashboards：
  - 以 `ConfigMap` 方式输出 dashboard JSON（默认启用）

### 最小可用（推荐：kube-prometheus-stack）

前提：集群已安装 Prometheus Operator（推荐 Helm 安装 `kube-prometheus-stack`）。

1. 安装/升级 ng-gateway 并启用 observability bundle：

```bash
helm upgrade --install ng-gateway ./ng-gateway -n ng --create-namespace \
  --set observability.enabled=true
```

2. 如果你的 `kube-prometheus-stack` Helm release 名不是默认的 `kube-prometheus-stack`，需要对齐 selector label：

```bash
helm upgrade --install ng-gateway ./ng-gateway -n ng --create-namespace \
  --set observability.enabled=true \
  --set observability.prometheusOperator.selectorLabelValue=<your-kps-release>
```

3. Grafana dashboards “默认是否可见”取决于 Grafana sidecar 的 namespace watch 策略：

- **方案 A（推荐）**：让 kube-prometheus-stack 的 grafana sidecar watch `ALL` namespaces（或包含 `ng`）
- **方案 B（无改监控栈）**：把 dashboards ConfigMap 直接创建到 Grafana 所在 namespace：

```bash
helm upgrade --install ng-gateway ./ng-gateway -n ng --create-namespace \
  --set observability.enabled=true \
  --set observability.grafanaDashboards.namespace=<grafana-namespace>
```

> 注意：方案 B 需要你的 Helm/RBAC 有权限在 `<grafana-namespace>` 创建 ConfigMap。

## Configuration

The following table lists the configurable parameters and their default values.

### Global Parameters

| Parameter                | Description                   | Default        |
| ------------------------ | ----------------------------- | -------------- |
| `global.imageRegistry`   | Global Docker image registry  | `""`           |
| `global.imagePullPolicy` | Global image pull policy      | `IfNotPresent` |
| `global.storageClass`    | Global storage class for PVCs | `""`           |

### Gateway Parameters

| Parameter | Description | Default |
| --- | --- | --- |
| `gateway.enabled` | Enable gateway deployment | `true` |
| `gateway.image.repository` | Gateway image repository | `ng-gateway` |
| `gateway.image.tag` | Gateway image tag | `latest` |
| `gateway.replicaCount` | Number of gateway replicas | `1` |
| `gateway.service.type` | Gateway service type | `ClusterIP` |
| `gateway.service.httpPort` | Gateway HTTP port | `8978` |
| `gateway.service.httpsPort` | Gateway HTTPS port (optional) | `8979` |
| `gateway.resources` | Gateway resource requests/limits | See values.yaml |
| `gateway.env` | Gateway environment variables (ConfigMap) | See values.yaml |

### UI（All-in-one 模式）

本 Chart 采用 **All-in-one** 架构：Web UI 静态资源由网关进程直接提供（同一端口 `/`），无需独立 UI Deployment/Service。

### Persistence Parameters

| Parameter | Description | Default |
| --- | --- | --- |
| `persistence.gatewayData.enabled` | Enable gateway data persistence | `true` |
| `persistence.gatewayData.size` | Gateway data PVC size | `10Gi` |
| `persistence.gatewayDrivers.enabled` | Enable gateway drivers persistence | `true` |
| `persistence.gatewayDrivers.size` | Gateway drivers PVC size | `1Gi` |
| `persistence.gatewayPlugins.enabled` | Enable gateway plugins persistence | `true` |
| `persistence.gatewayPlugins.size` | Gateway plugins PVC size | `1Gi` |

> PVC objects are only created when either `global.storageClass` or the per-volume `persistence.*.storageClass` is set. When no storage class is provided, the chart automatically mounts `emptyDir` volumes so the release can run on clusters that lack default storage.

### Ingress Parameters

| Parameter           | Description                 | Default |
| ------------------- | --------------------------- | ------- |
| `ingress.enabled`   | Enable ingress              | `false` |
| `ingress.className` | Ingress class name          | `""`    |
| `ingress.hosts`     | Ingress hosts configuration | `[]`    |
| `ingress.tls`       | Ingress TLS configuration   | `[]`    |

### Monitoring Parameters

| Parameter | Description | Default |
| --- | --- | --- |
| `observability.enabled` | Enable one-click observability bundle | `false` |
| `observability.scrape.kind` | Scrape resource kind (`ServiceMonitor` or `PodMonitor`) | `ServiceMonitor` |
| `observability.prometheusOperator.selectorLabelKey` | Prometheus Operator selector label key | `release` |
| `observability.prometheusOperator.selectorLabelValue` | Prometheus Operator selector label value | `kube-prometheus-stack` |
| `observability.alerts.enabled` | Enable PrometheusRule alerts | `true` |
| `observability.grafanaDashboards.enabled` | Enable Grafana dashboards ConfigMaps | `true` |

### Autoscaling Parameters

| Parameter | Description | Default |
| --- | --- | --- |
| `gateway.autoscaling.enabled` | Enable HPA | `false` |
| `gateway.autoscaling.minReplicas` | Minimum replicas | `1` |
| `gateway.autoscaling.maxReplicas` | Maximum replicas | `10` |
| `gateway.autoscaling.targetCPUUtilizationPercentage` | Target CPU utilization | `80` |
| `gateway.autoscaling.targetMemoryUtilizationPercentage` | Target memory utilization | `80` |

## Gateway Configuration

Gateway configuration is defined in `gateway.config` in `values.yaml` using a nested structure. The configuration is automatically converted to environment variables in a ConfigMap. The gateway uses the `NG__` prefix for most configuration variables.

### Configuration Structure

The configuration uses a nested YAML structure that mirrors the gateway's internal configuration:

```yaml
gateway:
  config:
    # Logging
    logLevel: 'info' # Maps to RUST_LOG
    timezone: 'Asia/Shanghai' # Maps to TZ

    # General configuration
    general:
      # Southward communication
      southward:
        driverSyncStartTimeout: 2000 # milliseconds (maps to NG__GENERAL__SOUTHWARD__START_TIMEOUT_MS)
        snapshot:
          deviceChangeCacheTtlMs: 600000
          gcIntervalMs: 60000
          gcWorkers: 2
          maxDevicesPerTick: 256

      # Northward communication
      northward:
        extensionStore:
          maxPending: 128
          maxBytes: 16777216
          maxRequestBytes: 262144
          maxResultBytes: 262144
          maxKeys: 256
          maxJsonDepth: 32
          requestTimeoutMs: 5000
        queueCapacity: 10000
        appSyncStartTimeout: 2000

      # Collector
      collector:
        collectionTimeout: 30000
        maxConcurrentCollections: 200
        retryAttempts: 3
        retryDelay: 1000

      # Logging runtime configuration
      logging:
        overrideDefaultTtlMs: 300000
        overrideMinTtlMs: 10000
        overrideMaxTtlMs: 1800000
        overrideCleanupIntervalMs: 5000
        ingestQueueCapacity: 10000

    # Web configuration
    web:
      routerPrefix: '/api'
      workers: 0
      port: 5678

      tls:
        mode: 'disabled' # HTTPS requires an explicit identity choice
        port: 5679
        managed:
          existingClaim: '' # Required stable PVC when mode=managed
          store: '/app/pki/web'
          dnsNames: ['gateway.example.com']
          ipAddresses: []
        provided:
          certificate: ''
          privateKey: ''

      cors:
        mode: 'allow_all'

      jwt:
        signingKeyFile: ''
        ttlSeconds: 3600
        issuer: 'ng-gateway'
        audience: 'ng-gateway-console'

    # Database
    db:
      sqlite:
        path: 'ng-gateway.db'
        timeout: 5000
        idleTimeout: 5000
        maxLifetime: 5000
        maxReadConnections: 4
```

### TLS Identity and Persistent Ownership

HTTPS defaults to `disabled`. HTTP `web.port` remains independently configured. Choose one mode; chart values keep `managed` and `provided` settings in separate maps, while the ConfigMap emits only the selected canonical `NG__WEB__TLS__*` fields. Obsolete `web.ssl`, General CA pairs, flat TLS identity fields, and unknown modes fail rendering; there are no compatibility aliases.

For `provided`, set explicit `gateway.config.web.tls.provided.certificate` and `privateKey` paths to the original regular files in the mounted `/app/data` volume. The backend reads those exact descriptors and never writes the files. Private keys must belong to the process user and deny group/other access. Symlink projections are rejected; this chart does not copy or import Secret material.

For `managed`, explicitly select an existing persistent claim with `gateway.config.web.tls.managed.existingClaim`, set the real DNS/IP names, and keep the store below `/app/pki/`. The claim is mounted at `/app/pki`; no `emptyDir` fallback is allowed for this identity. Keep that claim when replacing a Pod. Managed mode requires `replicaCount: 1` and autoscaling disabled, and selects Deployment strategy `Recreate` to retire old Pods before creating new Pods during a normal Deployment upgrade. Manual Pod deletion can still overlap termination; the backend's actual exclusive store lock rejects a competing owner. The chart's TLS schema rejects unknown mode-specific fields in merged values. A shared filesystem's lock and durability behavior still needs qualification on the actual Kubernetes/Linux storage backend.

An existing committed authority is never automatically rekeyed. Corrupt, partial, mismatched, or expired authority material fails closed. Preserve a legacy identity by selecting `provided` with its original pair; enabling a fresh managed authority requires an explicit trust change. Renewal preserves the committed authority and existing valid TLS connections. A leaf cannot outlive its authority; replace the trust configuration before that authority expires.

### Type Conversion

All configuration values are automatically converted to strings in the ConfigMap:

- **Numbers** (integers, floats) are converted to string representation
- **Booleans** are converted to "true" or "false"
- **Strings** remain as strings

### Environment Variable Mapping

The nested configuration structure is automatically converted to environment variables:

- `logLevel` → `RUST_LOG`
- `timezone` → `TZ`
- `general.name` → `NG__GENERAL__NAME`
- `general.southward.driverSyncStartTimeout` → `NG__GENERAL__SOUTHWARD__START_TIMEOUT_MS`
- `web.port` → `NG__WEB__PORT`
- `web.tls.mode` → `NG__WEB__TLS__MODE` (disabled/provided/managed)
- And so on...

The conversion follows the pattern: nested paths are converted to uppercase with `__` separators and prefixed with `NG__` (except for special cases like `RUST_LOG` and `TZ`).

## Examples

### Basic Installation

```bash
helm install my-gateway ./ng-gateway
```

### Installation with NodePort Service

```yaml
# values.yaml
gateway:
  service:
    type: NodePort
    nodePort:
      http: 30080
      https: 30443
```

```bash
helm install my-gateway ./ng-gateway -f values.yaml
```

### Installation with Ingress

```yaml
# values.yaml
ingress:
  enabled: true
  className: 'nginx'
  annotations:
    kubernetes.io/ingress.class: nginx
  hosts:
    - host: gateway.example.com
  tls:
    - secretName: gateway-tls
      hosts:
        - gateway.example.com
```

### Installation with High Availability

```yaml
# values.yaml
gateway:
  replicaCount: 3
  autoscaling:
    enabled: true
    minReplicas: 3
    maxReplicas: 10
  podDisruptionBudget:
    enabled: true
    minAvailable: 2
```

### Installation with Custom Storage

```yaml
# values.yaml
persistence:
  gatewayData:
    enabled: true
    storageClass: 'fast-ssd'
    size: 50Gi
```

If you omit `storageClass`, the chart will mount `emptyDir` volumes instead of provisioning PVCs.

The gateway data PVC contains the SQLite database and its installation identity. A
Deployment with this PVC supports at most one replica, including the bounds of an
enabled HPA. Upgrades use `Recreate` and interrupt service while the replacement Pod
starts.

Set `gateway.config.general.shutdownTimeoutMs` to configure the Gateway's
shutdown budget. The Pod grace period is the next whole second after that budget,
so the default 60,000 ms produces a 61-second grace period. The container reads
this setting from the chart's ConfigMap with precedence over `envFromSecrets`.

## Upgrading

```bash
# Upgrade with new values
helm upgrade my-gateway ./ng-gateway -f new-values.yaml

# Upgrade with set parameters
helm upgrade my-gateway ./ng-gateway \
  --set gateway.image.tag=v1.1.0
```

## Uninstallation

```bash
helm uninstall my-gateway
```

**Note:** PVCs are only created when a storage class is configured. If you created PVCs and want to keep data, set `persistence.*.enabled: false` before uninstalling, or manually delete the deployment while keeping PVCs.

## Troubleshooting

### Check Pod Status

```bash
kubectl get pods -l app.kubernetes.io/instance=my-gateway
```

### View Logs

```bash
# Gateway logs
kubectl logs -l app.kubernetes.io/component=gateway -f
```

### Check ConfigMap

```bash
kubectl get configmap my-gateway-gateway-config -o yaml
```

### Port Forward for Testing

```bash
# Gateway
kubectl port-forward svc/my-gateway-gateway 8978:8978
```

## Offline Installation

For offline installation, see the offline packaging script documentation.

## Support

For issues and questions, please refer to:

- [Project README](../../../README.md)
- [Deploy README](../../README.md)
