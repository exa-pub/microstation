#!/bin/sh
# Deploy the installer (public/ and worker/) to Cloudflare as https://flash.microstation.ai/.
#
#   ./deploy.sh              deploy the page and the Worker as committed (no build step)
#
# Credentials: CLOUDFLARE_API_TOKEN and CLOUDFLARE_ACCOUNT_ID from the environment, or from the
# file named by CLOUDFLARE_ENV_FILE (keep it outside the repository). wrangler: $WRANGLER if set,
# else `npx wrangler`.
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
if [ -z "${CLOUDFLARE_API_TOKEN:-}" ] || [ -z "${CLOUDFLARE_ACCOUNT_ID:-}" ]; then
    ENV_FILE="${CLOUDFLARE_ENV_FILE:-}"
    [ -n "$ENV_FILE" ] && [ -r "$ENV_FILE" ] || { echo "deploy.sh: no Cloudflare credentials (set CLOUDFLARE_API_TOKEN and CLOUDFLARE_ACCOUNT_ID, or CLOUDFLARE_ENV_FILE)" >&2; exit 1; }
    set -a; . "$ENV_FILE"; set +a
fi
cd "$HERE"
if [ -n "${WRANGLER:-}" ]; then
    exec "$WRANGLER" deploy
else
    exec npx --yes wrangler@4 deploy
fi
