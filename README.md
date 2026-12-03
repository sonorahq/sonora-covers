# sonora-covers

The server behind Sonora's Discord covers.

## Run

```sh
docker build -t sonora-covers .
docker run -d -p 8080:8080 --name sonora-covers sonora-covers
```

Or without Docker: `cargo run --release`.

| Variable     | Default               | Meaning                                       |
| ------------ | --------------------- | --------------------------------------------- |
| `PORT`       | `8080`                | Port to listen on                             |
| `RUST_LOG`   | `sonora_covers=info`  | Log level                                     |
| `PUBLIC_URL` | the request's host    | Address the covers are served under           |
| `MAX_MEMORY` | `268435456`           | Bytes of covers kept at once, oldest go first |

Put it behind a reverse proxy with TLS. Discord only loads covers over https.

## Endpoints

| Path           | Answer                                             |
| -------------- | -------------------------------------------------- |
| `GET /`        | `sonora-covers`                                    |
| `GET /health`  | `ok` while the server is up                        |
| `POST /upload` | Takes a cover the way Uguu does and answers its address |
| `GET /<name>`  | The cover, for three hours after its upload        |

`sonora-covers health` exits with 0 while the local server answers `/health`. The Docker image
uses it as its health check.

## Use it in Sonora

Settings -> Integrations -> Discord: turn off **Use the official cover server** and type the
server's address, such as `https://covers.example.com`.
