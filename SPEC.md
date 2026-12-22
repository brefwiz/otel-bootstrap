---
service: otel-bootstrap
wire_surface: proto-source
surface_kind: library
version_ecosystem: rust
proto_packages: []
openapi_path: ~
capability_exposes: [telemetry-bootstrap]
capability_consumes: []
sdk_languages: [rust]
ci_snowflakes: []
sdk_surfaces:
  nonblocking-stdout-log:
    contract: tests/features/nonblocking_stdout_log.feature
    targets:
      rust:
        delivery: package
        packages: [otel-bootstrap]
---
