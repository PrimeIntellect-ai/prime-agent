### Fixed

- Honored `HTTPS_PROXY`/`https_proxy`, `HTTP_PROXY`/`http_proxy`, `ALL_PROXY`/`all_proxy`, and `NO_PROXY`/`no_proxy` environment variables during WebSocket transport setup via HTTP `CONNECT` tunneling with preserved end-to-end TLS verification and Basic proxy authentication.
