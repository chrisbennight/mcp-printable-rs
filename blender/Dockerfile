# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183

ARG SOURCE_REVISION=unknown

FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS fetch

ARG BLENDER_VERSION=5.2.6
ARG BLENDER_SHA256=cb46b4a3f2cb033e4a1813d024ca5b184bd8738194e5aca8e6d313cd8a4cde4e
ARG URLLIB3_WHEEL_URL=https://files.pythonhosted.org/packages/92/9d/c4e665119135114480843e7ab388fa94d8480650450e6f8e26b70d323a4c/urllib3-2.8.0-py3-none-any.whl
ARG URLLIB3_SHA256=0cf3cae568d36aa9576b28dfb35f11328f1cb974ca7647d9475ebb86c75ac6e3
ARG CERTIFI_WHEEL_URL=https://files.pythonhosted.org/packages/32/d1/a3652fe2c19134d0d15922177821d863cbd7e842d53a21bbe7e8e3a1b5ac/certifi-2026.10.23-py3-none-any.whl
ARG CERTIFI_SHA256=e9b54de76e530bb6cf0ccd036787103acb58fd42ba930ea8bf948ddbaa2f61d1
ARG DOCUTILS_WHEEL_URL=https://files.pythonhosted.org/packages/47/c2/147f3302953496a8cd6e4ae53f51b8d1633e684f3bf2f298507a7e9cf5eb/docutils-0.23.2-py3-none-any.whl
ARG DOCUTILS_SHA256=6a1fd7a2f948c0f79c004e7667a1e33a7bd201c3eacdcdede797bf5d5ac23d57
# VirtualGL 3.1.5.
ARG VIRTUALGL_URL=https://api.github.com/repos/VirtualGL/virtualgl/releases/assets/514703793
ARG VIRTUALGL_SHA256=df3f7788ce41b182a47c0d298e5cd6d2d63579522cb41825970b7726e825485e

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl xz-utils \
    && rm -rf /var/lib/apt/lists/* \
    && curl --fail --location --proto '=https' --tlsv1.2 \
       --retry 3 --retry-all-errors --connect-timeout 15 --max-time 600 --retry-max-time 1200 \
       --output /tmp/blender.tar.xz \
       "https://download.blender.org/release/Blender5.2/blender-${BLENDER_VERSION}-linux-x64.tar.xz" \
    && echo "${BLENDER_SHA256}  /tmp/blender.tar.xz" | sha256sum --check --strict \
    && mkdir -p /opt/blender \
    && tar --extract --xz --file /tmp/blender.tar.xz \
       --directory /opt/blender --strip-components=1 \
    && curl --fail --location --proto '=https' --tlsv1.2 \
       --retry 3 --retry-all-errors --connect-timeout 15 --max-time 120 --retry-max-time 300 \
       --output /tmp/urllib3-2.8.0-py3-none-any.whl "${URLLIB3_WHEEL_URL}" \
    && echo "${URLLIB3_SHA256}  /tmp/urllib3-2.8.0-py3-none-any.whl" | sha256sum --check --strict \
    && curl --fail --location --proto '=https' --tlsv1.2 \
       --retry 3 --retry-all-errors --connect-timeout 15 --max-time 120 --retry-max-time 300 \
       --output /tmp/certifi-2026.10.23-py3-none-any.whl "${CERTIFI_WHEEL_URL}" \
    && echo "${CERTIFI_SHA256}  /tmp/certifi-2026.10.23-py3-none-any.whl" | sha256sum --check --strict \
    && curl --fail --location --proto '=https' --tlsv1.2 \
       --retry 3 --retry-all-errors --connect-timeout 15 --max-time 120 --retry-max-time 300 \
       --output /tmp/docutils-0.23.2-py3-none-any.whl "${DOCUTILS_WHEEL_URL}" \
    && echo "${DOCUTILS_SHA256}  /tmp/docutils-0.23.2-py3-none-any.whl" | sha256sum --check --strict \
    && /opt/blender/5.2/python/bin/python3.13 -m pip install \
       --no-cache-dir --no-deps --force-reinstall \
       /tmp/urllib3-2.8.0-py3-none-any.whl /tmp/certifi-2026.10.23-py3-none-any.whl \
       /tmp/docutils-0.23.2-py3-none-any.whl \
    && rm -rf \
       /opt/blender/5.2/python/bin \
       /opt/blender/5.2/python/lib/python3.13/ensurepip \
       /opt/blender/5.2/python/lib/python3.13/site-packages/pip* \
       /opt/blender/5.2/python/lib/python3.13/site-packages/setuptools*

RUN curl --fail --location --proto '=https' --tlsv1.2 \
       --retry 3 --retry-all-errors --connect-timeout 15 --max-time 120 --retry-max-time 300 \
       --header 'Accept: application/octet-stream' \
       --output /tmp/virtualgl.deb "${VIRTUALGL_URL}" \
    && echo "${VIRTUALGL_SHA256}  /tmp/virtualgl.deb" | sha256sum --check --strict

FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979

COPY --from=fetch /tmp/virtualgl.deb /tmp/virtualgl.deb

RUN apt-get update \
    && apt-get upgrade -y \
    && apt-get install -y --no-install-recommends \
       ca-certificates \
       libdbus-1-3 \
       libdecor-0-0 \
       libegl1 \
       libfontconfig1 \
       libfreetype6 \
       libgl1 \
       libice6 \
       libpulse0 \
       libsm6 \
       libtinfo6 \
       libwayland-client0 \
       libwayland-egl1 \
       libx11-6 \
       libxext6 \
       libxfixes3 \
       libxi6 \
       libxinerama1 \
       libxkbcommon0 \
       libxrandr2 \
       libxrender1 \
       libxxf86vm1 \
       python3 \
       tini \
       xauth \
       xvfb \
       /tmp/virtualgl.deb \
    && rm /tmp/virtualgl.deb \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 printable \
    && useradd --uid 10001 --gid 10001 --create-home --shell /usr/sbin/nologin printable \
    && mkdir -p /opt/printable /run/printable-blender /workspace \
    && chown 10001:10001 /run/printable-blender /workspace

COPY --from=fetch /opt/blender /opt/blender
COPY LICENSE /usr/share/doc/printable/LICENSE
COPY --chown=10001:10001 addon /opt/printable/addon
COPY --chown=10001:10001 scripts/run-headless-blender /opt/printable/scripts/run-headless-blender

ARG SOURCE_REVISION
ARG SOURCE_REPOSITORY=https://github.com/chrisbennight/mcp-printable-rs
LABEL org.opencontainers.image.source="${SOURCE_REPOSITORY}" \
      org.opencontainers.image.revision="${SOURCE_REVISION}" \
      org.printable.role="blender"

ENV BLENDER_BIN=/opt/blender/blender \
    HOME=/home/printable \
    PYTHONDONTWRITEBYTECODE=1 \
    PRINTABLE_BLENDER_BIND=0.0.0.0 \
    PRINTABLE_BLENDER_STATE_DIR=/run/printable-blender \
    PRINTABLE_BLENDER_WORKSPACE_ROOT=/workspace

WORKDIR /opt/printable
USER 10001:10001

HEALTHCHECK --interval=2s --timeout=2s --start-period=30s --retries=5 \
    CMD ["python3", "/opt/printable/addon/printable_bridge/healthcheck.py"]

ENTRYPOINT ["/usr/bin/tini", "--", "/opt/printable/scripts/run-headless-blender"]
