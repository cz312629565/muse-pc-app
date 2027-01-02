// @ts-nocheck
// Muse PC hosted relay: Worker + PairRoom Durable Object.
// Port of app/crates/relay/src/main.rs semantics (see SPEC_CF_RELAY.md).
import { DurableObject } from "cloudflare:workers";

const REQUEST_TYPES = new Set([
  "exec",
  "file_read",
  "file_write",
  "file_list",
  "state_get",
  "set_paused",
  "approval_decision",
  "proc_start",
  "proc_list",
  "proc_kill",
  "proc_tail",
  "proc_write",
  "mcp_list",
  "mcp_call",
  "uia_snapshot",
  "screenshot",
  "uia_action",
  "input",
  "input_batch",
  "window_list",
  "window_raise",
  "model_infer",
  "signed",
]);

const RELAY_ONLY_TYPES = new Set(["client_key", "pairing_completed", "pairing_code"]);

function linkIdFromUrl(url) {
  const fromQuery = url.searchParams.get("link");
  if (fromQuery) return fromQuery;
  const parts = url.pathname.split("/").filter((p) => p.length > 0);
  if (parts[0] === "link" && parts[1]) {
    try {
      return decodeURIComponent(parts[1]);
    } catch {
      return parts[1];
    }
  }
  return null;
}

function clientKeyFrame(pubkey) {
  return JSON.stringify({ type: "client_key", pubkey: pubkey ?? null });
}

function pairingCompletedFrame() {
  return JSON.stringify({ type: "pairing_completed" });
}

// Pairing brute-force limiter: after MAX_PAIRING_ATTEMPTS consecutive
// failed pairing-code attempts in a room, the current pairing code is
// burned (the device must announce a fresh one) and pairing attempts
// are refused for PAIRING_COOLDOWN_MS. The counter and the cooldown
// deadline are persisted in Durable Object storage, so client
// reconnects and isolate evictions do not reset them.
const MAX_PAIRING_ATTEMPTS = 5;
const PAIRING_COOLDOWN_MS = 30_000;

export class PairRoom extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    this.sql = ctx.storage.sql;
    this.sql.exec(
      "CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT)"
    );
    this.sql.exec(
      "CREATE TABLE IF NOT EXISTS queue (id INTEGER PRIMARY KEY AUTOINCREMENT, frame TEXT NOT NULL)"
    );
    // Old persisted queues predate expiry; treat those entries as expired.
    try { this.sql.exec("ALTER TABLE queue ADD COLUMN expires_at INTEGER NOT NULL DEFAULT 0"); } catch {}
    ctx.setWebSocketAutoResponse(
      new WebSocketRequestResponsePair('{"type":"ping"}', '{"type":"pong"}')
    );
    // The expected pairing code IS persisted here, diverging from
    // the Rust relay, which keeps it in process memory only. That is
    // safe for the Rust relay because its process memory lives as
    // long as the relay session. A Durable Object isolate can be
    // evicted while its websockets hibernate, which would silently
    // drop an in-memory code: the device stays connected, but every
    // later pairing attempt is rejected. Persisting the code in the
    // meta table makes it survive isolate eviction.
    this.loaded = false;
    this.cache = {
      device_pubkey: null,
      paired: false,
      client_pubkey: null,
      pairing_completed_pending: false,
      expected_pairing_code: null,
      pairing_attempts: 0,
      pairing_cooldown_until: null,
    };
  }

  loadState() {
    if (this.loaded) return this.cache;
    this.loaded = true;
    try {
      const rows = this.sql
        .exec("SELECT k, v FROM meta")
        .toArray();
      for (const row of rows) {
        if (!(row.k in this.cache)) continue;
        try {
          this.cache[row.k] = JSON.parse(row.v);
        } catch {
          this.cache[row.k] = row.v;
        }
      }
    } catch {
      // Fresh room: defaults stand.
    }
    return this.cache;
  }

  saveState() {
    // Mirror Rust save(): write the persisted slice. Callers invoke
    // this ONLY when a mutation set their dirty flag.
    const c = this.cache;
    const entries = [
      ["device_pubkey", c.device_pubkey],
      ["paired", c.paired],
      ["client_pubkey", c.client_pubkey],
      ["pairing_completed_pending", c.pairing_completed_pending],
      ["expected_pairing_code", c.expected_pairing_code],
      ["pairing_attempts", c.pairing_attempts],
      ["pairing_cooldown_until", c.pairing_cooldown_until],
    ];
    for (const [k, v] of entries) {
      this.sql.exec(
        "INSERT INTO meta (k, v) VALUES (?, ?) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
        k,
        JSON.stringify(v ?? null)
      );
    }
  }

  pairingLockedOut(state) {
    return (
      state.pairing_cooldown_until !== null &&
      state.pairing_cooldown_until !== undefined &&
      Date.now() < state.pairing_cooldown_until
    );
  }

  // Record one failed pairing-code attempt. On reaching the limit,
  // burn the current code and start the cooldown. Callers persist:
  // every call site either saves immediately or reaches the saveState
  // on its dirty path before returning.
  notePairingFailure(state) {
    state.pairing_attempts = (state.pairing_attempts || 0) + 1;
    if (state.pairing_attempts >= MAX_PAIRING_ATTEMPTS) {
      state.expected_pairing_code = null; // burned
      state.pairing_attempts = 0;
      state.pairing_cooldown_until = Date.now() + PAIRING_COOLDOWN_MS;
    }
  }

  // A successful pairing, or the device announcing a fresh code,
  // clears the limiter.
  resetPairingLimiter(state) {
    state.pairing_attempts = 0;
    state.pairing_cooldown_until = null;
  }

  attachmentOf(ws) {
    try {
      return ws.deserializeAttachment();
    } catch {
      return null;
    }
  }

  openSockets() {
    return this.ctx.getWebSockets().filter((ws) => {
      const a = this.attachmentOf(ws);
      return a && a.stage === "open" && a.authenticated === true;
    });
  }

  deviceSocket(except) {
    for (const ws of this.openSockets()) {
      if (except && ws === except) continue;
      const a = this.attachmentOf(ws);
      if (a && a.role === "device") return ws;
    }
    return null;
  }

  clientSockets() {
    return this.openSockets().filter((ws) => {
      const a = this.attachmentOf(ws);
      return a && a.role === "client";
    });
  }

  safeSend(ws, text) {
    try {
      ws.send(text);
    } catch {
      // Peer already gone; runtime will drop it from getWebSockets().
    }
  }

  async fetch(request) {
    if (request.headers.get("Upgrade") !== "websocket") {
      return new Response("websocket upgrade required", { status: 426 });
    }
    const url = new URL(request.url);
    const linkId = linkIdFromUrl(url);
    const pair = new WebSocketPair();
    const client = pair[0];
    const server = pair[1];
    this.ctx.acceptWebSocket(server);
    server.serializeAttachment({ stage: "hello", linkId });
    setTimeout(() => {
      const a = this.attachmentOf(server);
      if (a && a.stage !== "open") { try { server.serializeAttachment({ stage: "closed" }); server.close(1008, "authentication timeout"); } catch {} }
    }, 10000);
    return new Response(null, { status: 101, webSocket: client });
  }

  async webSocketMessage(ws, message) {
    if (typeof message !== "string") {
      // Binary frames are ignored (Rust forward loop skips non-text).
      return;
    }
    const attachment = this.attachmentOf(ws) || { stage: "hello", linkId: null };
    if (attachment.stage === "hello") {
      await this.handleHello(ws, attachment, message);
    } else if (attachment.stage === "challenge") {
      await this.handleChallenge(ws, attachment, message);
    } else if (attachment.stage === "open" && attachment.authenticated === true) {
      this.handleForward(ws, attachment, message);
    } else {
      ws.close(1008);
    }
  }

  async handleChallenge(ws, attachment, text) {
    ws.serializeAttachment({ ...attachment, stage: "verifying" });
    try {
      const response = JSON.parse(text);
      if (response.type !== "challenge_response" || !/^[0-9a-f]{128}$/.test(response.signature)) throw new Error("bad signature");
      const bytes = (s) => Uint8Array.from(s.match(/../g), (x) => parseInt(x, 16));
      const key = await crypto.subtle.importKey("raw", bytes(attachment.hello.pubkey), { name: "Ed25519" }, false, ["verify"]);
      const signed = new TextEncoder().encode(`muse-relay-auth-v1\n${attachment.hello.role}\n${attachment.linkId}\n${attachment.nonce}`);
      if (!await crypto.subtle.verify("Ed25519", key, bytes(response.signature), signed)) throw new Error("bad signature");
      if (this.attachmentOf(ws)?.stage !== "verifying") return;
      await this.handleHello(ws, attachment, JSON.stringify(attachment.hello), true);
    } catch { try { ws.close(1008); } catch {} }
  }

  async handleHello(ws, attachment, text, verified = false) {
    let hello;
    try {
      hello = JSON.parse(text);
    } catch {
      ws.close(1008);
      return;
    }
    if (!hello || typeof hello !== "object") {
      ws.close(1008);
      return;
    }
    // Fail closed: there is no fallback token. If the RELAY_TOKEN
    // secret is not set on the Worker, every hello is rejected.
    const expectedToken = this.env.RELAY_TOKEN;
    if (!expectedToken || hello.token !== expectedToken) {
      ws.close(1008);
      return;
    }
    const role = hello.role;
    if (role !== "device" && role !== "client") {
      ws.close(1008);
      return;
    }
    if (
      typeof hello.link_id !== "string" ||
      hello.link_id.length === 0 ||
      hello.link_id !== attachment.linkId
    ) {
      ws.close(1008);
      return;
    }
    const linkId = attachment.linkId;
    if (typeof hello.pubkey !== "string" || !/^[0-9a-f]{64}$/.test(hello.pubkey)) { ws.close(1008); return; }
    if (!verified) {
      const nonce = Array.from(crypto.getRandomValues(new Uint8Array(32)), b => b.toString(16).padStart(2, "0")).join("");
      ws.serializeAttachment({ stage: "challenge", linkId, hello, nonce });
      this.safeSend(ws, JSON.stringify({ type: "challenge", nonce }));
      return;
    }
    const state = this.loadState();
    let dirty = false;

    const helloPubkey = typeof hello.pubkey === "string" ? hello.pubkey : null;
    const helloPairing =
      typeof hello.pairing_code === "string" ? hello.pairing_code : null;
    const helloClientPubkey = helloPubkey;
    if (role === "client" && ((state.paired && !state.client_pubkey) || (state.client_pubkey != null && state.client_pubkey !== helloPubkey))) { ws.close(1008); return; }

    if (role === "device") {
      if (helloPubkey !== null) {
        if (state.device_pubkey === null || state.device_pubkey === undefined) {
          state.device_pubkey = helloPubkey;
          dirty = true;
        } else if (state.device_pubkey !== helloPubkey) {
          ws.close(1008);
          return;
        }
      }
      if (helloPairing !== null) {
        // Device announced (or replaced) its pairing code: persist
        // it so it survives isolate eviction. A fresh announcement
        // is also the recovery path out of a limiter burn/cooldown.
        state.expected_pairing_code = helloPairing;
        this.resetPairingLimiter(state);
        dirty = true;
      }
      // Replacement: a different socket currently registered as the
      // device is closed.
      const oldDevice = this.deviceSocket(ws);
      // Register: mark this socket open as device BEFORE computing
      // peers below? Rust registers inside the lock, then sends
      // welcome/pre/queued over its channel. We set the attachment
      // at the end per spec; replacement close happens now.
      if (oldDevice) {
        try {
          oldDevice.close(1000);
        } catch {}
      }
      const pre = [];
      if (state.client_pubkey !== null && state.client_pubkey !== undefined || state.paired) {
        pre.push(clientKeyFrame(state.client_pubkey ?? null));
      }
      if (state.pairing_completed_pending) {
        pre.push(pairingCompletedFrame());
        state.pairing_completed_pending = false;
        dirty = true;
      }
      this.expireQueue();
      // Keep delivered entries until the authenticated device acknowledges them.
      let queued = [];
      try {
        queued = this.sql
          .exec("SELECT id, frame FROM queue ORDER BY id ASC")
          .toArray()
          .map((r) => JSON.stringify({ ...JSON.parse(r.frame), queue_id: r.id }));
      } catch {
        queued = [];
      }
      if (dirty) this.saveState();
      ws.serializeAttachment({ stage: "open", linkId, role, authenticated: true });
      this.safeSend(
        ws,
        JSON.stringify({ type: "welcome", link_id: linkId, device_online: true })
      );
      for (const f of pre) this.safeSend(ws, f);
      for (const q of queued) this.safeSend(ws, q);
    } else {
      // client
      let justPaired = false;
      const lockedOut = this.pairingLockedOut(state);
      if (!state.paired) {
        if (state.expected_pairing_code !== null && !lockedOut) {
          if (helloPairing !== null && helloPairing === state.expected_pairing_code) {
            state.paired = true;
            state.expected_pairing_code = null; // burned, persisted via saveState below
            this.resetPairingLimiter(state);
            justPaired = true;
            dirty = true;
          } else {
            // Wrong (or missing) code against a live expected code:
            // count it toward the brute-force limiter and persist
            // the counter before rejecting, so reconnects cannot
            // reset it.
            this.notePairingFailure(state);
            this.saveState();
            ws.close(1008);
            return;
          }
        } else {
          // Race fix: device has not announced a code yet — or the
          // code was burned by the limiter / pairing is in cooldown.
          // Either way there is nothing to pair against.
          ws.close(1008);
          return;
        }
      } else if (state.expected_pairing_code !== null && helloPairing !== null) {
        if (!lockedOut && helloPairing === state.expected_pairing_code) {
          state.expected_pairing_code = null; // burned, persisted via saveState below
          this.resetPairingLimiter(state);
          justPaired = true;
          dirty = true;
        } else if (helloPairing !== state.expected_pairing_code) {
          // Non-matching presented code on a paired room is ignored
          // as before (the connection proceeds), but it counts
          // toward the limiter: enough of them burn the outstanding
          // rotation code and start the cooldown. Persisted via the
          // saveState on the dirty path below.
          this.notePairingFailure(state);
          dirty = true;
        }
        // A matching code presented during cooldown is not honored
        // (no re-pair), but the already-paired client still connects
        // normally.
      }
      const device = this.deviceSocket(ws);
      const deviceOnline = device !== null;
      if (justPaired) {
        state.client_pubkey = helloClientPubkey;
        state.pairing_completed_pending = true;
        dirty = true;
        if (device) {
          this.safeSend(device, pairingCompletedFrame());
          this.safeSend(device, clientKeyFrame(state.client_pubkey));
          state.pairing_completed_pending = false;
        }
      }
      if (dirty) this.saveState();
      ws.serializeAttachment({ stage: "open", linkId, role, authenticated: true });
      this.safeSend(
        ws,
        JSON.stringify({
          type: "welcome",
          link_id: linkId,
          device_online: deviceOnline,
        })
      );
    }
  }

  handleForward(ws, attachment, text) {
    let parsed = null;
    let type;
    try {
      parsed = JSON.parse(text);
      if (parsed && typeof parsed === "object") {
        type = typeof parsed.type === "string" ? parsed.type : undefined;
      }
    } catch {
      type = undefined;
    }
    const role = attachment.role;
    if (role === "device") {
      if (type === "queue_ack") {
        if (Number.isSafeInteger(parsed.id) && parsed.id > 0) {
          this.sql.exec("DELETE FROM queue WHERE id = ?", parsed.id);
        }
        return;
      }
      if (type === "pairing_code") {
        if (parsed && typeof parsed.code === "string") {
          // Code rotation announced mid-session: persist the
          // replacement so it survives isolate eviction. A fresh
          // announcement also clears the pairing limiter.
          const state = this.loadState();
          state.expected_pairing_code = parsed.code;
          this.resetPairingLimiter(state);
          this.saveState();
        }
        return; // never forwarded
      }
      for (const client of this.clientSockets()) {
        this.safeSend(client, text);
      }
    } else if (role === "client") {
      if (type !== undefined && RELAY_ONLY_TYPES.has(type)) {
        return; // spoofed relay-only frame: drop
      }
      const device = this.deviceSocket(ws);
      if (device) {
        // Only the relay may assign queue IDs; otherwise a client can
        // make a live request acknowledge an unrelated queued entry.
        if (parsed && typeof parsed === "object" && "queue_id" in parsed) {
          delete parsed.queue_id;
          text = JSON.stringify(parsed);
        }
        this.safeSend(device, text);
      } else if (type !== undefined && REQUEST_TYPES.has(type)) {
        this.expireQueue();
        const count = this.sql.exec("SELECT COUNT(*) AS n FROM queue").toArray()[0].n;
        if (count >= 100) {
          this.safeSend(ws, JSON.stringify({type: "error", id: parsed.id ?? parsed.req_id ?? null, code: "queue_full", message: "offline queue is full"}));
        } else {
          this.sql.exec("INSERT INTO queue (frame, expires_at) VALUES (?, ?)", text, Date.now() + 300000);
        }
      }
      // else drop
    }
  }

  expireQueue() {
    const expired = this.sql.exec("SELECT id, frame FROM queue WHERE expires_at <= ?", Date.now()).toArray();
    for (const row of expired) {
      let request = {};
      try { request = JSON.parse(row.frame); } catch {}
      const error = JSON.stringify({type: "error", id: request.id ?? request.req_id ?? null, code: "queue_expired", message: "offline request expired"});
      for (const client of this.clientSockets()) this.safeSend(client, error);
      this.sql.exec("DELETE FROM queue WHERE id = ?", row.id);
    }
  }

  async webSocketClose(ws, code, reason, wasClean) {
    // No explicit state changes: the runtime drops closed sockets
    // from getWebSockets().
  }

  async webSocketError(ws, error) {
    // Same as close.
  }
}

export default {
  async fetch(request, env, ctx) {
    if (request.headers.get("Upgrade") !== "websocket") {
      return new Response("websocket upgrade required", { status: 426 });
    }
    const url = new URL(request.url);
    const linkId = linkIdFromUrl(url);
    if (!linkId) {
      return new Response("missing link id", { status: 400 });
    }
    const id = env.PAIR_ROOM.idFromName(linkId);
    const stub = env.PAIR_ROOM.get(id);
    return stub.fetch(request);
  },
};
