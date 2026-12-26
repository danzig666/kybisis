# Next to this file, the build needs the static program `kybisis` for the machine's processor.
FROM scratch
COPY --chmod=755 kybisis /kybisis
ENTRYPOINT ["/kybisis"]
CMD ["home-assistant"]
