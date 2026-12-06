// Unit tests of the pieces of colibri.js that the programs of the harness cannot reach.
//   node unit.mjs

import assert from "node:assert/strict";
import { decoderFor, defaultUtcOffset, MAX_TIMER_MS, start } from "../colibri.js";

const collect = () => {
  const parts = [];
  return { parts, write: decoderFor((text) => parts.push(text)) };
};

// A character split between two writes comes out whole, once.
{
  const { parts, write } = collect();
  write(new Uint8Array([0x61, 0xc3]));
  write(new Uint8Array([0xa9, 0x62]));
  write.flush();
  assert.equal(parts.join(""), "aéb");
}

// A character cut off at the end of the stream is not lost silently.
{
  const { parts, write } = collect();
  write(new Uint8Array([0x61, 0xe2, 0x82]));
  assert.equal(parts.join(""), "a");
  write.flush();
  assert.equal(parts.join(""), "a\uFFFD");
}

assert.equal(MAX_TIMER_MS, 2147483647);

// The page's time zone, in seconds east of UTC, asked for the instant (daylight saving changes it).
{
  const saved = process.env.TZ;
  const january = Date.UTC(2024, 0, 15) / 1000;
  const july = Date.UTC(2024, 6, 15) / 1000;
  process.env.TZ = "Asia/Kolkata";
  assert.equal(defaultUtcOffset(january), 19_800);
  process.env.TZ = "America/New_York";
  assert.equal(defaultUtcOffset(january), -18_000);
  assert.equal(defaultUtcOffset(july), -14_400);
  process.env.TZ = "UTC";
  assert.equal(defaultUtcOffset(january), 0);
  assert.ok(Number.isNaN(defaultUtcOffset(Number.NaN)));
  if (saved === undefined) delete process.env.TZ;
  else process.env.TZ = saved;
}

// Re-entrant handle.stop() from inside stdout during colibri_tick must not call colibri_stop()
// until colibri_tick returns, and must not schedule further ticks.
{
  const uleb = (n) => {
    const out = [];
    do {
      let b = n & 0x7f;
      n >>>= 7;
      if (n !== 0) b |= 0x80;
      out.push(b);
    } while (n !== 0);
    return out;
  };
  const str = (s) => {
    const bytes = new TextEncoder().encode(s);
    return [...uleb(bytes.length), ...bytes];
  };
  const vec = (items) => [...uleb(items.length), ...items.flat()];
  const sec = (id, body) => [id, ...uleb(body.length), ...body];
  const body = (bytes) => [...uleb(bytes.length), ...bytes];

  const types = vec([
    [0x60, 3, 0x7f, 0x7f, 0x7f, 0], // 0: (i32, i32, i32) -> ()
    [0x60, 1, 0x7f, 1, 0x7f],       // 1: (i32) -> i32
    [0x60, 2, 0x7f, 0x7f, 0],       // 2: (i32, i32) -> ()
    [0x60, 2, 0x7f, 0x7f, 1, 0x7f], // 3: (i32, i32) -> i32
    [0x60, 1, 0x7c, 1, 0x7f],       // 4: (f64) -> i32
    [0x60, 0, 1, 0x7c],             // 5: () -> f64
    [0x60, 0, 1, 0x7f],             // 6: () -> i32
    [0x60, 0, 0],                   // 7: () -> ()
  ]);
  const imports = vec([[...str("env"), ...str("host_write"), 0x00, 0]]);
  const funcs = vec([[1], [2], [3], [4], [5], [6], [7]]);
  const memories = vec([[0x00, 0x01]]);
  const globals = vec([[0x7f, 0x01, 0x41, 0x00, 0x0b]]); // mut i32 in_tick = 0
  const exports = vec([
    [...str("memory"), 0x02, 0],
    [...str("colibri_alloc"), 0x00, 1],
    [...str("colibri_free"), 0x00, 2],
    [...str("colibri_start"), 0x00, 3],
    [...str("colibri_tick"), 0x00, 4],
    [...str("colibri_next_deadline"), 0x00, 5],
    [...str("colibri_exit_code"), 0x00, 6],
    [...str("colibri_stop"), 0x00, 7],
  ]);
  const code = vec([
    body([0x00, 0x41, 0x10, 0x0b]), // colibri_alloc: 16
    body([0x00, 0x0b]), // colibri_free
    body([0x00, 0x41, 0x00, 0x0b]), // colibri_start: STATE.running
    // colibri_tick: in_tick = 1; host_write(1, 0, 3); in_tick = 0; return 0
    body([
      0x00,
      0x41, 0x01, 0x24, 0x00,
      0x41, 0x01, 0x41, 0x00, 0x41, 0x03, 0x10, 0x00,
      0x41, 0x00, 0x24, 0x00,
      0x41, 0x00, 0x0b,
    ]),
    // colibri_next_deadline: 10.0 ms
    body([0x00, 0x44, 0, 0, 0, 0, 0, 0, 0x24, 0x40, 0x0b]),
    // colibri_exit_code: 1
    body([0x00, 0x41, 0x01, 0x0b]),
    // colibri_stop: if (in_tick) unreachable; host_write(1, 3, 8)
    body([
      0x00,
      0x23, 0x00, 0x04, 0x40, 0x00, 0x0b,
      0x41, 0x01, 0x41, 0x03, 0x41, 0x08, 0x10, 0x00,
      0x0b,
    ]),
  ]);
  const data = vec([[0x00, 0x41, 0x00, 0x0b, ...str("hi\nstopped\n")]]);
  const wasmBytes = new Uint8Array([
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00,
    ...sec(1, types),
    ...sec(2, imports),
    ...sec(3, funcs),
    ...sec(5, memories),
    ...sec(6, globals),
    ...sec(7, exports),
    ...sec(10, code),
    ...sec(11, data),
  ]);
  const module = await WebAssembly.compile(wasmBytes);

  const timers = [];
  let nextId = 1;
  let nowMs = 0;
  const outputs = [];
  const states = [];
  let handle;

  handle = await start({
    wasm: module,
    pack: new Uint8Array([1, 2, 3]),
    stdout: (text) => {
      outputs.push(text);
      if (text === "hi\n") {
        handle.stop();
      }
    },
    stderr: () => {},
    console: null,
    requestAnimationFrame: (fn) => {
      const id = nextId++;
      timers.push({ id, fn });
      return id;
    },
    cancelAnimationFrame: (id) => {
      const idx = timers.findIndex((t) => t.id === id);
      if (idx !== -1) timers.splice(idx, 1);
    },
    setTimeout: (fn) => {
      const id = nextId++;
      timers.push({ id, fn });
      return id;
    },
    clearTimeout: (id) => {
      const idx = timers.findIndex((t) => t.id === id);
      if (idx !== -1) timers.splice(idx, 1);
    },
    now: () => nowMs,
    nowUnix: () => 1_700_000_000,
    utcOffset: () => 0,
    onState: (s) => states.push(s),
  });

  assert.equal(timers.length, 1);
  nowMs += 16;
  timers.shift().fn();

  const result = await handle.finished;
  assert.deepEqual(result, { state: "failed", exitCode: 1 });
  assert.deepEqual(outputs, ["hi\n", "stopped\n"]);
  assert.deepEqual(states, ["running", "failed"]);
  assert.equal(handle.tickCount, 1);
  assert.equal(timers.length, 0);
}

console.log("colibri.js unit tests passed");
