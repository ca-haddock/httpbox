# Login & Session-System

## Überblick

Login läuft über ein klassisches Cookie-Session-System. Kein JWT, kein OAuth — alles selbst implementiert in `src/auth.rs`.

---

## Login-Flow

```
Browser                    Axum                        SQLite
  │                          │                            │
  │  POST /login             │                            │
  │  username=x&password=y ──►                            │
  │                          │  hash_password(y)          │
  │                          │  → SHA-256(y) als Hex      │
  │                          │                            │
  │                          │  SELECT id FROM users      │
  │                          │  WHERE username=x          │
  │                          │  AND password_hash=hash ──►│
  │                          │◄── user_id (oder leer) ────│
  │                          │                            │
  │                          │  UUID v4 generieren        │
  │                          │  INSERT INTO sessions      │
  │                          │  (token, user_id,          │
  │                          │   expires_at=now+12h) ────►│
  │                          │                            │
  │◄── 303 /browse/ ─────────│                            │
  │    Set-Cookie:           │                            │
  │    session=<UUID>        │                            │
```

---

## Folge-Requests (Auth-Middleware)

Jede geschützte Route (`/browse/`, `/upload/`, `/download/`, `/logout`) läuft durch `require_auth`:

```
Browser                    Axum (require_auth)          SQLite
  │                          │                            │
  │  GET /browse/            │                            │
  │  Cookie: session=<UUID> ─►                            │
  │                          │  Cookie-Header parsen      │
  │                          │  "session=..." extrahieren │
  │                          │                            │
  │                          │  SELECT u.id, u.username   │
  │                          │  FROM sessions s           │
  │                          │  JOIN users u ON ...       │
  │                          │  WHERE token=UUID          │
  │                          │  AND expires_at > now ────►│
  │                          │◄── AuthUser (oder leer) ───│
  │                          │                            │
  │                          │  AuthUser in Request-      │
  │                          │  Extension ablegen         │
  │                          │  → Handler aufrufen        │
  │◄── 200 Browse-Page ──────│                            │
```

Kein gültiger Token → sofort `303 /login`, kein Handler wird aufgerufen.

---

## Passwort-Hashing

```
password → SHA-256 → Hex-String → in DB speichern
```

Kein Salt. Schwach gegen Rainbow-Tables, aber für ein privates BBS ausreichend. Wer stärker will: `argon2` oder `bcrypt` einbauen.

---

## Session-Cookie

```
session=<UUID-v4>; HttpOnly; Secure; SameSite=Lax; Max-Age=43200; Path=/
```

| Flag | Bedeutung |
|---|---|
| `HttpOnly` | JS kann den Cookie nicht lesen |
| `Secure` | Nur über HTTPS gesendet |
| `SameSite=Lax` | Schutz gegen CSRF bei normalen Links |
| `Max-Age=43200` | 12 Stunden Gültigkeit im Browser |

Die DB-Seite läuft unabhängig: `expires_at = now + 43200s`. Abgelaufene Sessions werden beim nächsten Login-Versuch aufgeräumt (`DELETE FROM sessions WHERE expires_at < now`).

---

## Datenbankschema (relevante Tabellen)

```sql
CREATE TABLE users (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    username      TEXT    NOT NULL UNIQUE,
    password_hash TEXT    NOT NULL,   -- SHA-256 Hex
    quota_bytes   INTEGER,            -- NULL = unbegrenzt
    created_at    INTEGER NOT NULL    -- Unix-Timestamp
);

CREATE TABLE sessions (
    token      TEXT    PRIMARY KEY,   -- UUID v4
    user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    expires_at INTEGER NOT NULL       -- Unix-Timestamp
);
```

---

## Logout

`POST /logout` löscht den Session-Eintrag aus der DB und schickt einen Cookie mit `Max-Age=0` zurück — dadurch löscht der Browser ihn sofort.
