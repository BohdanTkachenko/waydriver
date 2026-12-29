# Stage 0: Model downloader for OCR-backed visual locator
FROM fedora:42 AS model-downloader
RUN dnf install -y curl && dnf clean all
RUN mkdir -p /models \
    && curl -fsSL https://ocrs-models.s3-accelerate.amazonaws.com/text-detection.onnx -o /models/text-detection.onnx \
    && curl -fsSL https://ocrs-models.s3-accelerate.amazonaws.com/text-recognition.onnx -o /models/text-recognition.onnx

# Stage 1: Publishable builder base image
# Fedora 42 matches the runtime image, so binaries built here are ABI-compatible
# with the runtime. Users extend this image to build their own GTK4 apps for
# testing against waydriver-mcp.
FROM fedora:42 AS builder-base

# gtk4-devel-tools provides gtk4-demo and gtk4-widget-factory — the real
# shipping GTK apps the AT-SPI event-cache measurement (waydriver-e2e's
# atspi_event_cache_real_app_measurement) drives. Lives here so the dev
# container inherits them; the production runtime images derive from
# runtime-base instead, so they stay slim.
RUN dnf install -y \
    gcc g++ make pkg-config meson ninja-build cmake \
    dbus-devel at-spi2-core-devel \
    gstreamer1-devel gstreamer1-plugins-base-devel \
    pipewire-devel \
    gtk4-devel glib2-devel libadwaita-devel \
    gtk4-devel-tools \
    && dnf clean all

RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable --profile minimal
ENV PATH="/root/.cargo/bin:${PATH}"

# Stage 2: Build the MCP server and the e2e fixture. Both end up in the
# builder image; downstream stages pick which binaries to carry forward.
FROM builder-base AS builder

WORKDIR /src
COPY . .
RUN cargo build --release -p waydriver-mcp -p waydriver-fixture-gtk \
    && cargo build --release -p waydriver-examples --example gnome_calculator

# Stage 2b: The command line and its e2e tests, for the e2e image only.
FROM builder AS cli-e2e-builder

RUN cargo test --release -p waydriver-cli --test e2e --no-run \
    && cp "$(find target/release -name 'e2e-*' -type f -executable -print -quit)" /waydriver-cli-e2e

# Stage 3: Base runtime image — shared pieces for both production and e2e.
FROM fedora:42 AS runtime-base

RUN dnf install -y \
    dbus dbus-x11 at-spi2-core \
    mutter pipewire wireplumber pipewire-gstreamer \
    gstreamer1 gstreamer1-plugins-base gstreamer1-plugins-good \
    gsettings-desktop-schemas \
    && dnf clean all

COPY --from=model-downloader /models /usr/share/waydriver/ocrs-models
ENV WAYDRIVER_OCRS_DETECTION_MODEL=/usr/share/waydriver/ocrs-models/text-detection.onnx
ENV WAYDRIVER_OCRS_RECOGNITION_MODEL=/usr/share/waydriver/ocrs-models/text-recognition.onnx

COPY --from=builder /src/target/release/waydriver-mcp /usr/local/bin/
COPY docker-entrypoint.sh /usr/local/bin/

ENTRYPOINT ["docker-entrypoint.sh"]

# Stage 4a (default): production image — just waydriver-mcp. Users bring
# their own app binaries via bind-mount or a derived image.
FROM runtime-base AS runtime

# Stage 4b: e2e image — adds the GTK4 fixture binary and its runtime
# dependencies. Drives `cargo test -p waydriver-mcp --test e2e -- --ignored`
# in CI and when reproducing e2e locally via `docker build --target
# runtime-e2e -t waydriver-mcp-e2e .`.
FROM runtime-base AS runtime-e2e

RUN dnf install -y gtk4 libadwaita && dnf clean all
COPY --from=builder /src/target/release/waydriver-fixture-gtk /usr/local/bin/
# The CLI's e2e tests, run in CI with `docker run waydriver-mcp-e2e
# waydriver-cli-e2e --ignored`. They look for both programs where cargo built
# them.
COPY --from=cli-e2e-builder /waydriver-cli-e2e /usr/local/bin/
COPY --from=cli-e2e-builder /src/target/release/waydriver \
    /src/target/release/waydriver-fixture-gtk /src/target/release/

# Stage 4c: examples image — adds gnome-calculator and the example
# binaries from `crates/waydriver-examples`. The CI `examples` job
# runs the example end-to-end against this image; locally reproduce
# via `docker build --target runtime-examples -t waydriver-examples .`
# and `docker run --rm waydriver-examples gnome_calculator`.
FROM runtime-base AS runtime-examples

RUN dnf install -y gtk4 libadwaita gnome-calculator && dnf clean all
COPY --from=builder /src/target/release/examples/gnome_calculator /usr/local/bin/
