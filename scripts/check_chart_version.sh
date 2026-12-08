#!/usr/bin/env bash
# deploy/chart 的 appVersion 必须等于 docker-compose.yml 里镜像的默认标签。
set -euo pipefail
cd "$(dirname "$0")/.."

compose_tag=$(sed -n 's|.*UTOPIA_IMAGE:-ghcr.io/deeplethe/utopia:\([^}]*\)}.*|\1|p' docker-compose.yml)
chart_version=$(sed -n 's/^appVersion: *"\{0,1\}\([^"]*\)"\{0,1\}$/\1/p' deploy/chart/Chart.yaml)

if [ -z "$compose_tag" ] || [ "$compose_tag" != "$chart_version" ]; then
    echo "::error::deploy/chart appVersion '$chart_version' != docker-compose.yml image tag '$compose_tag'"
    exit 1
fi
echo "appVersion $chart_version matches docker-compose.yml"
