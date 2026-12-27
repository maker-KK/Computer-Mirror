# Security Policy

## Network & Transport Security Model

Computer Mirror v2.0 is designed for **private encrypted overlay networks (Tailscale, WireGuard, ZeroTier) and trusted private LANs**.

- **Do NOT expose ports `48760/UDP`, `48761/UDP`, or `48762/TCP` directly to the public internet.**
  - The video (`CMV2`), audio (`CMA2`), control (`CMC2`), and file transfer (`CMF2`) streams rely on your underlying VPN/WireGuard tunnel for transport confidentiality.
- **Default peer restriction**:
  - When `allowed_peers` is empty, hosts only accept connections from RFC 1918 private LANs (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`), Tailscale/CGNAT (`100.64.0.0/10`), and loopback (`127.0.0.0/8`). Public WAN IPs are rejected unless explicitly allowlisted.
  - For stricter isolation, set explicit `allowed_peers = ["100.64.x.y"]` in `computer-mirror.toml`.
- **HMAC-SHA256 Pre-Shared Key (PSK) Authentication**:
  - Configure `auth_psk` on the host (`[host] auth_psk = "..."` or `COMPUTER_MIRROR_PSK` env var) and matching `auth_psk` on the viewer target (or in the Launcher UI).
  - Every `HelloReq` is authenticated using a replay-resistant HMAC-SHA256 tag over the request header, UTC timestamp (±120s window), and 128-bit random salt, verified in constant time.
  - After handshake, all control and TCP file transfer connections require the active session's CSPRNG 128-bit `nonce` and `session_id`.
- **Windows `SYSTEM` Service File Transfer Isolation**:
  - In Windows Service mode (`--service` / `--session-worker`), TCP file transfers are **fail-closed**: access is refused while the host is on the `Winlogon` lock screen or has no logged-on user, and all filesystem operations execute under the active interactive user's impersonated token (`ImpersonateLoggedOnUser`), never as `NT AUTHORITY\SYSTEM`.
  - UNC paths (`\\server\share`), Win32 device namespaces (`\\.\`, `\\?\`), relative paths, `..` traversal, and symlink/NTFS junction escapes are blocked.

- **Mobile/AI gateway (`mirror-mobile`)**:
  - The VPN proxy adds the owner header to *every* request from the owner's devices, so that header alone is not proof of intent. Browser requests from another site (`Origin` not matching `Host`, or `Sec-Fetch-Site: cross-site`/`same-site`) are refused with `403`.
  - The owner header is honored only when `Host` is an IP address, a single-label name, or a `*.ts.net` name. Behind a proxy with any other domain, sign in with the PIN.
  - `mobile-pin.txt` is created readable by its owner only (Unix). A file without a PIN of 6 or more digits is replaced with a new PIN.

## Reporting a Vulnerability

If you discover a security vulnerability in Computer Mirror, please report it privately via **GitHub Security Advisories** ("Security" → "Report a vulnerability" on the repository) rather than opening a public issue.

Please include:
- A clear description of the vulnerability and impact
- Reproduction steps or proof-of-concept
- Affected OS / architecture / version
