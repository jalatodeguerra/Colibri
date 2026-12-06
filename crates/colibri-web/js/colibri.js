// colibri.js: runs a Colibri program (a pack) with colibri.wasm in a page, or under node.
//
//   import { run } from "./colibri.js";
//   const result = await run({ wasm: "colibri.wasm", pack: "app.pack", stdout: element });
//
// The wasm module cannot block the page, so it never runs a program to its end: `colibri_start`
// runs it to its first `wait`, and from then on this loop calls `colibri_tick(dt)` with the time
// that has passed. `colibri_next_deadline()` says when the next tick is needed: on the next frame
// (requestAnimationFrame) while a coroutine is due or polls, with a timer (setTimeout) when the
// next one is further away, and not at all while nothing is due (the program then ends).
//
// Everything the loop touches can be injected, so that a test under node drives it with a fake
// clock: `fetch`, `requestAnimationFrame`, `cancelAnimationFrame`, `setTimeout`, `clearTimeout`,
// `now` (milliseconds, monotonic), `nowUnix` (seconds since 1970), `utcOffset` (the time zone at a
// unix time, in seconds east of UTC) and `random` (fills a Uint8Array).
//
// Exports: `run(options)`, `runInPage(options)`, `STATE` and `FRAME_MS`.

/** The states `colibri_start` and `colibri_tick` return. */
export const STATE = Object.freeze({ running: 0, done: 1, failed: 2 });

/** A deadline closer than this is a tick on the next frame; a later one is a timer. */
export const FRAME_MS = 1000 / 60;

/** What `run` resolves to when the program is over. */
const names = ["running", "done", "failed"];

/**
 * Bytes of a file: `source` is a URL (fetched), or bytes already (ArrayBuffer, typed array). A
 * compiled `WebAssembly.Module` is passed through (a test compiles the runner once).
 */
async function load(source, fetchFn, what) {
  if (source instanceof WebAssembly.Module) return source;
  if (typeof source === "string" || source instanceof URL) {
    const response = await fetchFn(source);
    if (!response.ok) {
      throw new Error(`cannot load the ${what} (${source}): ${response.status}`);
    }
    return new Uint8Array(await response.arrayBuffer());
  }
  if (source instanceof ArrayBuffer) return new Uint8Array(source);
  if (ArrayBuffer.isView(source)) {
    return new Uint8Array(source.buffer, source.byteOffset, source.byteLength);
  }
  throw new Error(`the ${what} must be a URL or bytes`);
}

/**
 * Compiles and instantiates the wasm module: streams from a URL when `instantiateStreaming` is
 * available (falling back to `arrayBuffer()` + `instantiate` on MIME/streaming errors), or loads
 * bytes / a pre-compiled `WebAssembly.Module`.
 */
async function instantiateWasm(source, fetchFn, imports) {
  if (source instanceof WebAssembly.Module) {
    return WebAssembly.instantiate(source, imports);
  }
  if (typeof source === "string" || source instanceof URL) {
    const response = await fetchFn(source);
    if (!response.ok) {
      throw new Error(`cannot load the runner (${source}): ${response.status}`);
    }
    if (
      typeof WebAssembly.instantiateStreaming === "function" &&
      typeof response.clone === "function"
    ) {
      try {
        const { instance } = await WebAssembly.instantiateStreaming(response.clone(), imports);
        return instance;
      } catch {
        // Wrong MIME type or streaming failure: fall back to arrayBuffer + instantiate.
      }
    }
    const bytes = new Uint8Array(await response.arrayBuffer());
    return (await WebAssembly.instantiate(bytes, imports)).instance;
  }
  const bytes = await load(source, fetchFn, "runner");
  return (await WebAssembly.instantiate(bytes, imports)).instance;
}

/** A function that takes text, from what the caller gave: a function, an element, or nothing. */
function textSink(target) {
  if (typeof target === "function") return target;
  if (target && typeof target === "object" && "textContent" in target) {
    const doc = target.ownerDocument ?? globalThis.document;
    if (typeof target.appendChild === "function" && typeof doc?.createTextNode === "function") {
      return (text) => {
        target.appendChild(doc.createTextNode(text));
      };
    }
    return (text) => {
      target.textContent += text;
    };
  }
  return () => {};
}

/**
 * Decodes UTF-8 that arrives in pieces, which may split a character. The function takes bytes;
 * its `flush()` ends the stream, so that a character left half written shows as U+FFFD instead of
 * vanishing. (Exported for the tests.)
 */
export function decoderFor(sink) {
  const decoder = new TextDecoder("utf-8");
  const write = (bytes) => {
    const text = decoder.decode(bytes, { stream: true });
    if (text) sink(text);
  };
  write.flush = () => {
    const text = decoder.decode();
    if (text) sink(text);
  };
  return write;
}

/** The longest delay `setTimeout` takes: a larger one is read as a 32-bit number and fires at once. */
export const MAX_TIMER_MS = 2 ** 31 - 1;

/** The default `utcOffset`: the page's time zone at that instant (it changes with daylight saving). */
export function defaultUtcOffset(unixSeconds) {
  const minutesWest = new Date(unixSeconds * 1000).getTimezoneOffset();
  // An instant `Date` cannot represent gives NaN, which the module reads as UTC.
  return 0 - minutesWest * 60;
}

/** The default `random`: `crypto.getRandomValues` in chunks (it takes at most 65536 bytes). */
function defaultRandom(bytes) {
  for (let at = 0; at < bytes.length; at += 65536) {
    globalThis.crypto.getRandomValues(bytes.subarray(at, at + 65536));
  }
}

/**
 * Runs a program.
 *
 * Options (all but `wasm` and `pack` are optional):
 * - `wasm`, `pack`: a URL or the bytes of `colibri.wasm` (or a compiled `WebAssembly.Module`) and of
 *   the pack.
 * - `stdout`, `stderr`: a function that takes text, or an element (its `textContent` grows). The
 *   error stream also goes to `console.error`, unless `console` is `null`.
 * - `fetch`, `requestAnimationFrame`, `cancelAnimationFrame`, `setTimeout`, `clearTimeout`, `now`,
 *   `nowUnix`, `utcOffset`, `random`, `console`: what the page has, replaced by a test.
 * - `onState(name)`: called when the program starts and when it ends.
 *
 * Resolves, when the program is over, to `{ state: "done" | "failed", exitCode }`. Rejects when
 * the wasm module cannot be loaded or its instance is lost (a trap, which also writes
 * "internal error" to the error stream first). `stop()` of the result of `start` ends it early.
 */
export async function run(options) {
  const handle = await start(options);
  return handle.finished;
}

/** [`run`], with the handle: `{ finished: Promise, stop(), tickCount }`. */
export async function start(options) {
  const g = globalThis;
  const fetchFn = options.fetch ?? g.fetch?.bind(g);
  const raf = options.requestAnimationFrame ?? g.requestAnimationFrame?.bind(g);
  const caf = options.cancelAnimationFrame ?? g.cancelAnimationFrame?.bind(g);
  const setTimer = options.setTimeout ?? g.setTimeout.bind(g);
  const clearTimer = options.clearTimeout ?? g.clearTimeout.bind(g);
  const now = options.now ?? (() => g.performance.now());
  const nowUnix = options.nowUnix ?? (() => Date.now() / 1000);
  const utcOffset = options.utcOffset ?? defaultUtcOffset;
  const random = options.random ?? defaultRandom;
  const con = options.console === undefined ? g.console : options.console;
  const outText = decoderFor(textSink(options.stdout));
  const pageErr = textSink(options.stderr);
  const errText = decoderFor((text) => {
    pageErr(text);
    con?.error(text.replace(/\n$/, ""));
  });

  let memory = null;
  const view = (ptr, len) => new Uint8Array(memory.buffer, ptr >>> 0, len >>> 0);
  const imports = {
    env: {
      host_write: (fd, ptr, len) => (fd === 2 ? errText : outText)(view(ptr, len)),
      host_now_real: () => now(),
      host_now_unix: () => nowUnix(),
      host_utc_offset: (unix) => utcOffset(unix),
      host_random: (ptr, len) => random(view(ptr, len)),
    },
  };
  const [instance, packBytes] = await Promise.all([
    instantiateWasm(options.wasm, fetchFn, imports),
    load(options.pack, fetchFn, "program"),
  ]);
  const x = instance.exports;
  memory = x.memory;

  let over = false;
  let trapped = false;
  let inTick = false;
  let stopPending = false;
  let timer = null; // { kind: "frame" | "timer", id }
  let last = now();
  let ticks = 0;
  let finish;
  let abandon;
  const finished = new Promise((resolve, reject) => {
    finish = resolve;
    abandon = reject;
  });

  function finishStop() {
    if (!trapped && typeof x.colibri_stop === "function") {
      try {
        x.colibri_stop();
      } catch {
        trapped = true;
      }
    }
    outText.flush();
    errText.flush();
    options.onState?.("failed");
    finish({ state: "failed", exitCode: 1 });
  }

  /** Ends the loop; the caller says how. */
  const conclude = (state, exitCode) => {
    if (over) return;
    over = true;
    cancelPending();
    const code = exitCode ?? x.colibri_exit_code();
    if (!trapped && typeof x.colibri_stop === "function") {
      try {
        x.colibri_stop();
      } catch {
        trapped = true;
      }
    }
    outText.flush();
    errText.flush();
    options.onState?.(names[state]);
    finish({ state: names[state], exitCode: code });
  };

  /**
   * An exception out of the module: the instance is lost. It is a trap (what the engine could say
   * is already on the error stream), or an error thrown by the page's own output function, which
   * passes through the module's frames.
   */
  const lost = (error) => {
    trapped = true;
    if (over) return;
    over = true;
    cancelPending();
    const why = error instanceof Error ? error.message : String(error);
    errText(new TextEncoder().encode(`the program stopped: the runner trapped or the page failed (${why})\n`));
    outText.flush();
    errText.flush();
    options.onState?.("failed");
    abandon(error);
  };

  function cancelPending() {
    if (!timer) return;
    if (timer.kind === "frame") caf?.(timer.id);
    else clearTimer(timer.id);
    timer = null;
  }

  /** Calls into the wasm module, turning a trap into `lost`. */
  const guarded = (call) => {
    try {
      return call();
    } catch (error) {
      lost(error);
      return null;
    }
  };

  /** Arranges the next tick from what the program says it needs. */
  function schedule() {
    if (over || timer) return;
    const delay = guarded(() => x.colibri_next_deadline());
    if (delay === null || over) return;
    if (delay < 0) {
      // Running, yet nothing will ever be due. The module ends a program that is stuck, so this
      // is a module that disagrees with itself: stop, as a failure.
      conclude(STATE.failed, 1);
      return;
    }
    const hidden = typeof document !== "undefined" && document.hidden;
    if (delay <= FRAME_MS && raf && !hidden) {
      timer = { kind: "frame", id: raf(onWake) };
    } else {
      // Rounded up: a timer that fires a hair early would find nothing due and ask again.
      // A delay too long for `setTimeout` is cut: the timer fires early, the tick finds nothing
      // due, and the next one is asked for. Not a number (it cannot be) is a frame.
      const ms = Number.isNaN(delay) ? 0 : Math.min(Math.ceil(delay), MAX_TIMER_MS);
      timer = { kind: "timer", id: setTimer(onWake, ms) };
    }
  }

  function onWake() {
    timer = null;
    if (over) return;
    const at = now();
    const dt = Math.max(0, (at - last) / 1000);
    last = at;
    ticks += 1;
    inTick = true;
    let state;
    try {
      state = guarded(() => x.colibri_tick(dt));
    } finally {
      inTick = false;
    }
    if (stopPending) {
      stopPending = false;
      finishStop();
      return;
    }
    if (state === null) return;
    if (state !== STATE.running) conclude(state);
    else schedule();
  }

  // The program starts here and runs to its first `wait`; the pack is copied by the module.
  const ptr = guarded(() => x.colibri_alloc(packBytes.length));
  if (ptr !== null) {
    try {
      view(ptr, packBytes.length).set(packBytes);
    } catch (error) {
      lost(error);
    }
    if (!over) {
      options.onState?.("running");
      last = now();
      const first = guarded(() => x.colibri_start(ptr, packBytes.length));
      if (first !== null) {
        const freed = guarded(() => x.colibri_free(ptr, packBytes.length));
        if (freed !== null && !over) {
          if (first !== STATE.running) conclude(first);
          else schedule();
        }
      }
    }
  }

  return {
    finished,
    /** Ends the run now, as a failure the page asked for. */
    stop() {
      if (over) return;
      over = true;
      cancelPending();
      if (inTick) {
        stopPending = true;
        return;
      }
      finishStop();
    },
    /** How many ticks the loop made (for tests). */
    get tickCount() {
      return ticks;
    },
  };
}

/**
 * [`run`] in a page: the output goes to the element `#colibri-output` (or `options.output`) and
 * the files are `colibri.wasm` and `app.pack` next to the page, unless `options` names others.
 */
export function runInPage(options = {}) {
  const output = options.output ?? document.getElementById("colibri-output");
  return run({
    wasm: new URL("colibri.wasm", import.meta.url),
    pack: new URL("app.pack", import.meta.url),
    stdout: output,
    stderr: output,
    ...options,
  });
}
