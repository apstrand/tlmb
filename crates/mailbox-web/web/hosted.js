import {
    loadCheckpoint,
    loadCredential,
    loadSettings,
    saveCheckpoint,
    saveCredential,
    saveSettings,
} from "./storage.js";

const STATE = 0;
const LENGTH = 1;
const READ_REQUEST = 1;
const READ_READY = 2;
const WRITE_REQUEST = 3;
const WRITE_DONE = 4;
const CLOSED = -1;
const FAILED = -2;

const siteConfig = fetch("config.json").then(async (response) => {
    if (!response.ok) throw new Error("hosted config.json is missing");
    return response.json();
});
let imageProxy;
let discoveryProxy;
export const ready = siteConfig.then(({ relay }) => {
    if (!relay) return;
    imageProxy = new URL("/_image", relay);
    imageProxy.protocol = imageProxy.protocol === "wss:" ? "https:" : "http:";
    discoveryProxy = new URL("/_discover", relay);
    discoveryProxy.protocol = discoveryProxy.protocol === "wss:" ? "https:" : "http:";
});

export function hostedImageUrl(source) {
    const parsed = new URL(source);
    if (!imageProxy || !["http:", "https:"].includes(parsed.protocol)) return source;
    const proxied = new URL(imageProxy);
    proxied.searchParams.set("url", parsed.href);
    return proxied.href;
}

async function context() {
    const settings = await loadSettings();
    const config = settings.config ?? {};
    const credentials = Object.create(null);
    const checkpoints = Object.create(null);
    await Promise.all(Object.keys(config.accounts ?? {}).map(async (id) => {
        const credential = await loadCredential(id);
        if (credential !== undefined) credentials[id] = credential;
        const checkpoint = await loadCheckpoint(id);
        if (checkpoint !== undefined) checkpoints[id] = checkpoint;
    }));
    return { config, credentials, checkpoints };
}

let cancelNetworkRead;
let readGeneration = 0;
async function workerCall(request, network, account, cancellable = false) {
    const worker = new Worker("hosted-worker.js", { type: "module" });
    let socket;
    let interval;
    let control;
    let data;
    let settled = false;
    const incoming = [];
    let incomingOffset = 0;

    const wake = (state, length = 0) => {
        Atomics.store(control, LENGTH, length);
        Atomics.store(control, STATE, state);
        Atomics.notify(control, STATE);
    };
    const service = () => {
        const state = Atomics.load(control, STATE);
        if (state === WRITE_REQUEST) {
            const length = Atomics.load(control, LENGTH);
            if (length < 0 || length > data.length) return wake(FAILED);
            try {
                socket.send(data.slice(0, length));
                wake(WRITE_DONE);
            } catch {
                wake(FAILED);
            }
        } else if (state === READ_REQUEST && incoming.length) {
            const current = incoming[0];
            const length = Math.min(
                Atomics.load(control, LENGTH),
                current.length - incomingOffset,
            );
            data.set(current.subarray(incomingOffset, incomingOffset + length));
            incomingOffset += length;
            if (incomingOffset === current.length) {
                incoming.shift();
                incomingOffset = 0;
            }
            wake(READ_READY, length);
        }
    };

    return new Promise((resolve, reject) => {
        const finish = (error, value) => {
            if (settled) return;
            settled = true;
            clearInterval(interval);
            socket?.close();
            worker.terminate();
            if (cancelNetworkRead === cancel) cancelNetworkRead = undefined;
            error ? reject(error) : resolve(value);
        };
        const cancel = () => finish(new Error("Message loading interrupted by an edit."));
        if (cancellable) cancelNetworkRead = cancel;
        worker.addEventListener("message", (event) => {
            if (event.data.ok) finish(null, event.data);
            else finish(new Error(event.data.error));
        });
        worker.addEventListener("error", (event) => {
            if (control) wake(FAILED);
            finish(new Error(event.message || "hosted worker failed"));
        });

        if (!network) {
            worker.postMessage(request);
            return;
        }
        if (!crossOriginIsolated || typeof SharedArrayBuffer === "undefined") {
            finish(new Error("This host must send COOP and COEP headers for mailbox sync."));
            return;
        }
        siteConfig.then(({ relay }) => {
            if (settled) return;
            if (!relay) {
                finish(new Error(
                    "This site was generated without a relay URL, so it cannot sync.",
                ));
                return;
            }
            const controlBuffer = new SharedArrayBuffer(Int32Array.BYTES_PER_ELEMENT * 2);
            const dataBuffer = new SharedArrayBuffer(64 * 1024);
            control = new Int32Array(controlBuffer);
            data = new Uint8Array(dataBuffer);
            const relayUrl = new URL(relay);
            if (relayUrl.pathname.replace(/\/+$/, "") === "") {
                if (!account?.imap_host) throw new Error("Account has no IMAP host.");
                const security = account.imap_security;
                const port = account.imap_port ?? (
                    ["starttls", "none", "plain"].includes(security) ? 143 : 993
                );
                relayUrl.searchParams.set("host", account.imap_host);
                relayUrl.searchParams.set("port", String(port));
            }
            socket = new WebSocket(relayUrl.href);
            socket.binaryType = "arraybuffer";
            interval = setInterval(service, 1);
            socket.addEventListener("open", () => {
                worker.postMessage({ ...request, controlBuffer, dataBuffer });
            });
            socket.addEventListener("message", (event) => {
                incoming.push(new Uint8Array(event.data));
                service();
            });
            socket.addEventListener("error", () => {
                wake(FAILED);
                finish(new Error("relay connection failed"));
            });
            socket.addEventListener("close", () => {
                if (Atomics.load(control, STATE) === READ_REQUEST) wake(CLOSED);
            });
        }).catch((error) => finish(error));
    });
}

async function core(method, args = {}, { network = false } = {}) {
    const current = await context();
    if (network && method === "sync") return syncAccounts(current, args);
    return exec(current, method, args);
}

async function exec(current, method, args, network = false, account, cancellable = false) {
    const response = await workerCall({
        operation: "exec",
        method,
        args: JSON.stringify(args),
        config: JSON.stringify(current.config),
        credentials: current.credentials,
        checkpoints: current.checkpoints,
        persist: ["sync", "ensure_body", "flag", "move", "snooze", "send"].includes(method),
    }, network, account, cancellable);
    for (const [id, snapshot] of Object.entries(response.snapshots ?? {})) {
        await saveCheckpoint(snapshot, id);
    }
    return response.result;
}

async function syncAccounts(current, args) {
    const result = { synced: [] };
    let firstError;
    for (const [id, account] of Object.entries(current.config.accounts ?? {})) {
        if (args.account && args.account !== id) continue;
        try {
            const reply = await exec({
                config: { ...current.config, accounts: { [id]: account } },
                credentials: { [id]: current.credentials[id] },
                checkpoints: current.checkpoints[id] ? { [id]: current.checkpoints[id] } : {},
            }, "sync", args, true, account);
            result.synced.push(...(reply.synced ?? []));
            if (args.account) result.coverage = reply.coverage;
            if (reply.submitted) {
                result.submitted ??= {};
                for (const [key, count] of Object.entries(reply.submitted)) {
                    result.submitted[key] = (result.submitted[key] ?? 0) + count;
                }
            }
        } catch (error) {
            (result.errors ??= []).push({ account: id, message: error.message });
            firstError ??= new Error(`${id}: ${error.message}`);
        }
    }
    if (!result.synced.length && firstError) throw firstError;
    if (args.account && !Object.hasOwn(current.config.accounts ?? {}, args.account)) {
        throw new Error(`Unknown account '${args.account}'.`);
    }
    return result;
}

// Fetch one recent header batch for the requested folders. Counts for the
// others do not require selecting them or downloading their messages.
export async function syncProgressively(args = {}, onProgress = async () => {}, signal) {
    const { accounts } = await api("/api/accounts");
    const selected = accounts.filter((account) => !args.account || args.account === account.id);
    const jobs = selected.flatMap((account) => (args.folders ?? ["INBOX"])
        .map((folder) => ({ account: account.id, folder })));
    const result = { synced: [], errors: [] };
    while (jobs.length && !signal?.aborted) {
        const job = jobs.shift();
        let reply;
        try {
            reply = await api("/api/sync", { method: "POST", body: JSON.stringify({
                ...args, full: false, account: job.account, folders: [job.folder],
                max_headers: args.max_headers ?? 100, max_prefetch: 0,
            }) });
        } catch (error) {
            result.errors.push({ account: job.account, message: `${job.folder}: ${error.message}` });
            continue;
        }
        result.synced.push(...reply.synced);
        result.errors.push(...(reply.errors ?? []));
        for (const report of reply.synced) {
            for (const error of report.errors ?? []) {
                result.errors.push({ account: job.account, message: `${error.folder}: ${error.error}` });
            }
        }
        await onProgress({ account: job.account, folder: job.folder, result });
        if (!args.folders && !signal?.aborted) {
            try {
                await api("/api/folders/refresh", { method: "POST", body: JSON.stringify({ account: job.account }) });
                await onProgress({ account: job.account, folder: job.folder, result });
            } catch (error) {
                result.errors.push({ account: job.account, message: `Folder counts: ${error.message}` });
            }
        }
    }
    result.stopped = Boolean(signal?.aborted);
    return result;
}

function body(options) {
    return options.body ? JSON.parse(options.body) : {};
}

function flagChanges(value) {
    return [
        ...(value.add ?? []).map((item) => `+${item}`),
        ...(value.remove ?? []).map((item) => `-${item}`),
        ...(value.add_tags ?? []).map((item) => `+tag:${item}`),
        ...(value.remove_tags ?? []).map((item) => `-tag:${item}`),
    ];
}

// Serialize calls so a read cannot overwrite a checkpoint changed by sync or
// another mutation while its Worker was running.
let pending = Promise.resolve();
export function api(path, options = {}) {
    if (options.method === "POST" && /\/api\/(move|flag|snooze|send)$/.test(path)) {
        readGeneration += 1;
        cancelNetworkRead?.();
    }
    const generation = readGeneration;
    const result = pending.then(() => dispatch(path, options, generation));
    pending = result.catch(() => {});
    return result;
}

async function dispatch(path, options, generation) {
    const url = new URL(path, location.href);
    const route = url.pathname.replace(/^\/api\//, "");
    const value = body(options);
    switch (`${options.method ?? "GET"} ${route}`) {
        case "POST body": return fetchBody(value);
        case "GET accounts": return core("accounts");
        case "GET ls": return core("ls", {
            query: url.searchParams.get("q") || undefined,
            limit: Number(url.searchParams.get("limit") || 50),
            cursor: url.searchParams.get("cursor") || undefined,
        });
        case "GET search": return core("search", {
            query: url.searchParams.get("q") || "",
            limit: Number(url.searchParams.get("limit") || 50),
        });
        case "GET show": return show({
            id: url.searchParams.get("id"),
            format: url.searchParams.get("format") || "md",
            thread: url.searchParams.get("thread") === "1",
            cached: url.searchParams.get("cached") === "1",
        }, generation);
        case "GET folders": return folders();
        case "GET identities": return core("identities");
        case "GET status": return core("status");
        case "GET outbox": return core("outbox");
        case "GET snoozed": return core("snoozed");
        case "GET reply": {
            const mode = url.searchParams.get("mode") || "sender";
            return core("reply_draft", {
                id: url.searchParams.get("id"),
                all: mode === "all",
                forward: mode === "forward",
            });
        }
        case "GET providers": return core("providers", {
            address: url.searchParams.get("address"),
        });
        case "GET discover": return discover(url.searchParams.get("address"));
        case "POST flag": return flag(value);
        case "POST move": return move(value);
        case "POST snooze": return core("snooze", value);
        case "POST send": return core("send", value);
        case "POST sync": return core("sync", value, { network: true });
        case "POST folders/refresh": return refreshFolderCounts(value.account);
        case "POST accounts/test": return test(value);
        case "POST accounts": return add(value);
        case "POST accounts/edit": return editAccount(value);
        case "GET settings": return guiSettings();
        case "POST settings": return saveGuiSettings(value);
        default: throw new Error(`hosted backend has no ${options.method ?? "GET"} ${route}`);
    }
}

/** `[gui]` from the served config, kept beside it in this browser's storage. */
const GUI_DEFAULTS = { swipe_left: "delete", swipe_right: "mark-read" };

async function guiSettings() {
    const settings = await loadSettings();
    return { ...GUI_DEFAULTS, ...settings.gui };
}

async function saveGuiSettings(changes) {
    const settings = await loadSettings();
    const gui = { ...GUI_DEFAULTS, ...settings.gui };
    for (const key of Object.keys(GUI_DEFAULTS)) {
        if (typeof changes?.[key] === "string") gui[key] = changes[key];
    }
    await saveSettings({ ...settings, gui });
    return gui;
}

async function discover(address) {
    await ready;
    if (!discoveryProxy) throw new Error(
        "Server discovery needs a configured mailbox relay.",
    );
    const url = new URL(discoveryProxy);
    url.searchParams.set("address", address || "");
    const response = await fetch(url, {
        headers: { Accept: "application/json" },
        credentials: "omit",
    });
    let result;
    try {
        result = await response.json();
    } catch {
        throw new Error(`Server discovery failed with HTTP ${response.status}.`);
    }
    if (!response.ok) throw new Error(result.error || `Server discovery failed with HTTP ${response.status}.`);
    return result;
}

/**
 * Fetches one message's body now, for the reader's "Download now".
 *
 * `show` already tries this when a message is opened, so reaching here means
 * that attempt did not happen or did not work — usually because the browser
 * was offline at the time. Trying again is the whole point of the button.
 */
async function fetchBody(args) {
    const shown = await core("show", { id: args.id, cached: true });
    const message = shown.message;
    if (!message) return { downloaded: false };
    const current = await context();
    const account = current.config.accounts?.[message.account];
    if (!account) return { downloaded: false };
    await exec(
        { ...current, config: { ...current.config, accounts: { [message.account]: account } } },
        "ensure_body",
        { id: args.id },
        true,
        account,
        true,
    );
    const after = await core("show", { id: args.id, cached: true });
    return { downloaded: Boolean(after.message?.body) };
}

async function show(args, generation) {
    const result = await core("show", args);
    const message = result.message;
    if (args.cached || !message || message.body || generation !== readGeneration || globalThis.navigator?.onLine === false) return result;
    // Headers arrive first. Fetch only the opened message's body, using the
    // owning account's relay, without waiting for background prefetch.
    try {
        const current = await context();
        const account = current.config.accounts?.[message.account];
        if (!account || generation !== readGeneration) return result;
        await exec({ ...current, config: {
            ...current.config, accounts: { [message.account]: account },
        } }, "ensure_body", { id: args.id }, true, account, true);
        return core("show", args);
    } catch {
        // Cached headers remain readable when the connection is unavailable.
        return result;
    }
}

async function folders() {
    const local = (await core("folders")).folders;
    const settings = await loadSettings();
    return { folders: local.map((folder) => {
        const remote = settings.remoteFolders?.[folder.account]?.find((item) => item.path === folder.path);
        return { ...folder, ...(remote ?? {}), downloaded: folder.total };
    }) };
}

async function refreshFolderCounts(id) {
    const current = await context();
    const account = current.config.accounts?.[id];
    if (!account) throw new Error(`Unknown account '${id}'.`);
    const result = await exec({ ...current, config: {
        ...current.config, accounts: { [id]: account },
    } }, "remote_folders", {}, true, account, true);
    const settings = await loadSettings();
    await saveSettings({ ...settings, remoteFolders: {
        ...settings.remoteFolders, [id]: result.folders,
    } });
    return result;
}

async function flag(value) {
    const result = await core("flag", { ids: value.ids, changes: flagChanges(value) });
    // The same reason as `move`: the folder list shows unread, and the cached
    // server counts would otherwise keep reporting the count from the last
    // sync until the next one.
    const record = result.messages?.find((message) => message.changed);
    const count = Math.max(1, result.messages?.filter((message) => message.changed).length ?? 0);
    const delta = value.add?.includes("seen") ? -count : value.remove?.includes("seen") ? count : 0;
    const messageFolder = record?.folder ?? value.folder;
    if (messageFolder && delta && value.account) {
        const settings = await loadSettings();
        const remote = settings.remoteFolders?.[value.account];
        if (remote) {
            const updated = remote.map((folder) => folder.path === messageFolder
                ? { ...folder, unread: Math.max(0, folder.unread + delta) }
                : folder);
            await saveSettings({ ...settings, remoteFolders: {
                ...settings.remoteFolders, [value.account]: updated,
            } });
        }
    }
    return result;
}

async function move(value) {
    const result = await core("move", value);
    // Keep cached server counts responsive until the queued move is replayed.
    // The page sends one request per source folder, and `unread` is how many
    // of the ids are unread.
    if (result.changed && value.ids?.length && value.account && value.source_folder) {
        const settings = await loadSettings();
        const remote = settings.remoteFolders?.[value.account];
        if (remote) {
            const target = remote.find((folder) => folder.path === value.folder || folder.special_use === value.folder);
            if (target && target.path !== value.source_folder) {
                const updated = remote.map((folder) => {
                    const sign = folder.path === value.source_folder ? -1 : folder.path === target.path ? 1 : 0;
                    return { ...folder, total: Math.max(0, folder.total + sign * value.ids.length),
                        unread: Math.max(0, folder.unread + sign * Number(value.unread ?? 0)) };
                });
                await saveSettings({ ...settings, remoteFolders: { ...settings.remoteFolders, [value.account]: updated } });
            }
        }
    }
    return result;
}

async function test(spec) {
    const prepared = await workerCall({
        operation: "prepare",
        args: JSON.stringify(spec),
    }, false);
    const account = prepared.result.config.accounts[prepared.result.id];
    const response = await workerCall({
        operation: "test",
        args: JSON.stringify(spec),
    }, true, account);
    return response.result;
}

async function add(spec) {
    await test(spec);
    let prepared = await workerCall({
        operation: "prepare",
        args: JSON.stringify(spec),
    }, false);
    const old = await context();
    if (!spec.id && Object.hasOwn(old.config.accounts ?? {}, prepared.result.id)) {
        prepared = await workerCall({
            operation: "prepare",
            args: JSON.stringify({ ...spec, id: spec.address }),
        }, false);
    }
    const account = prepared.result;
    const config = {
        ...old.config,
        accounts: { ...old.config.accounts, ...account.config.accounts },
    };
    if (Object.hasOwn(old.config.accounts ?? {}, account.id)) {
        throw new Error(`Account '${account.id}' already exists; choose a different account ID.`);
    }
    await saveCredential(account.id, spec.oauth_provider ? `oauth2:${spec.password}` : spec.password);
    await saveSettings({ ...await loadSettings(), config });
    return {
        id: account.id,
        address: spec.address,
        discovered: account.discovered,
        credential: "browser storage",
    };
}

async function editAccount(spec) {
    const settings = await loadSettings();
    const account = settings.config?.accounts?.[spec.id];
    if (!account) throw new Error(`Unknown account '${spec.id}'.`);
    const fields = ["address", "imap_host", "imap_user", "imap_security", "smtp_host", "smtp_user", "smtp_security"];
    for (const field of fields) if (spec[field]?.trim()) account[field] = spec[field].trim();
    for (const field of ["imap_port", "smtp_port"]) if (spec[field]) account[field] = Number(spec[field]);
    if (spec.password) await saveCredential(spec.id, spec.password);
    await saveSettings({ ...settings, config: settings.config });
    return { updated: spec.id };
}

export function hostedBodyUrl(message, images) {
    let html = message.body?.content ?? "<p>Message body has not been downloaded. Connect and reopen this message to load it.</p>";
    if (images) {
        const template = document.createElement("template");
        template.innerHTML = html;
        for (const image of template.content.querySelectorAll("img[data-blocked-src]")) {
            const source = image.getAttribute("data-blocked-src");
            try {
                image.setAttribute("src", hostedImageUrl(source));
            } catch {
                // Leave malformed remote references blocked.
            }
            image.removeAttribute("data-blocked-src");
        }
        html = template.innerHTML;
    }
    const policy = images
        ? "default-src 'none'; img-src https: http: data:; style-src 'unsafe-inline'"
        : "default-src 'none'; img-src data:; style-src 'unsafe-inline'";
    const bodyDocument = `<!doctype html><meta charset="utf-8">` +
        `<meta http-equiv="Content-Security-Policy" content="${policy}">` + html;
    return URL.createObjectURL(new Blob([bodyDocument], { type: "text/html" }));
}

/**
 * A message's bytes, or one part's, as a file to save.
 *
 * The body is fetched first if it is not here yet — through the owning
 * account's relay, as opening the message would — and then the core reads it
 * out of the local store. `filename` comes back already safe (§9).
 */
export async function hostedFile(message, part) {
    if (!message.body) await fetchBody({ id: message.id });
    const reply = part
        ? await core("attachment", { id: message.id, part })
        : await core("raw", { id: message.id });
    const bytes = Uint8Array.from(atob(reply.data), (c) => c.charCodeAt(0));
    return {
        filename: reply.filename,
        mime_type: reply.mime_type,
        blob: new Blob([bytes], { type: reply.mime_type }),
    };
}

// Types a browser shows without running anything. Everything else is opened
// as a download: a blob URL has this page's origin, so an HTML or SVG
// attachment opened as itself would run with the page's privileges — the
// thing §9 puts message bodies in a sandboxed frame to prevent.
const INERT = new Set([
    "application/pdf", "text/plain", "image/png", "image/jpeg", "image/gif", "image/webp",
]);

/** An attachment as something a new tab can open. */
export async function hostedAttachmentUrl(message, part) {
    const file = await hostedFile(message, part.part);
    const type = INERT.has(file.mime_type.toLowerCase()) ? file.mime_type : "application/octet-stream";
    const url = URL.createObjectURL(new Blob([file.blob], { type }));
    setTimeout(() => URL.revokeObjectURL(url), 60_000);
    return url;
}
