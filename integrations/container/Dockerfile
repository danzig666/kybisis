# The server and nothing else. The context is a directory with the static program `kybisis` for this
# processor, such as the artifact of the workflow `ci`. See docs/server.md.
FROM busybox:1.37-musl AS prepare
RUN mkdir /data

FROM scratch
COPY --chmod=755 kybisis /kybisis
# A new volume takes over the owner.
COPY --from=prepare --chown=65532:65532 /data /data
USER 65532:65532
VOLUME /data
EXPOSE 8787
ENTRYPOINT ["/kybisis"]
CMD ["serve"]
