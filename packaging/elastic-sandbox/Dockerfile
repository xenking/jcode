FROM ubuntu:24.04
ARG SANDBOX_UID=65532
COPY jcode /usr/local/bin/jcode
RUN chmod 0555 /usr/local/bin/jcode && mkdir /workspace && chown "$SANDBOX_UID:$SANDBOX_UID" /workspace && chmod 700 /workspace && /usr/local/bin/jcode --version
USER ${SANDBOX_UID}:${SANDBOX_UID}
WORKDIR /workspace
