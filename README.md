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
| `TRUSTED_PROXIES` | Cloudflare's ranges | Comma-separated proxy ranges whose `CF-Connecting-IP` and `X-Forwarded-For` are believed |

Put it behind a reverse proxy with TLS that sends `X-Forwarded-For`, and do not open its own port
to the internet, since uploads count per address. Discord only loads covers over https.

## Endpoints

| Path           | Answer                                             |
| -------------- | -------------------------------------------------- |
| `GET /`        | `sonora-covers`                                    |
| `GET /health`  | `ok` while the server is up                        |
| `POST /upload` | Takes a cover the way Uguu does and answers its address |
| `GET /<name>`  | The cover, for three hours after its upload        |

`sonora-covers health` exits with 0 while the local server answers `/health`. The Docker image
uses it as its health check.

## Limits

A cover is a JPEG, PNG or WebP picture of at most 1 MiB and 1024 pixels a side. Whatever follows the
picture in the file is left out. An upload may take 20 seconds, and 64 run at once. An
address may have 8 of them, an IPv6 `/48` 16 and a `/32` 32, and past that the answer is a 429.

A connection carries one request and lasts until the client closes it, 45 seconds at most. The server
holds 1024 of them. An
address may hold 32, an IPv6 `/48` 64 and a `/32` 256, and past that the answer is a 429.

An address has an allowance of 30 and gets one back every 15 seconds. An upload takes one, and one
more for every 128 KiB, so a common cover takes about 1.5 and the heaviest nine. An address is an
IPv4 address or an IPv6 `/64`. An IPv6 `/48` gets three times as much and a `/32` 64 times. Past
that the answer is a 429 with `Retry-After`.

At most 20 000 covers are kept, however little they weigh.

## Use it in Sonora

Settings -> Integrations -> Discord: turn off **Use the official cover server** and type the
server's address, such as `https://covers.example.com`.
