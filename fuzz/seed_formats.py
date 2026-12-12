#!/usr/bin/env python3
"""Rebuilds the seed corpora of the format targets from the texts the tests already use:

  seeds-json_decode/  JSON texts: the string literals of tests/golden/std/json_*.colibri and the Rust
                      tests of colibri-std, and the code samples of guide/std/json.md
  seeds-toml_decode/  TOML documents, the same way, from the toml goldens and guide/std/toml.md
  seeds-httpd/        requests: the literals with `HTTP/1.` of the httpd tests, `\\r\\n` decoded
  seeds-cbi/          interface files: the `.cbi` files of the repository, and the interface of each
                      standard module. The latter are printed by Rust, `colibri_std::interface(m)
                      .canonical_text()` for each name of `colibri_std::MODULES`, into a folder as
                      `std_<module>.cbi`; `--std DIR` takes that folder. Without it the seeds of
                      the standard modules that are already there stay.
  seeds-ws_frames/    streams of frames, made here (a choice byte, then frames the way `peek` reads them)

Every file is named by its SHA-1, as libFuzzer names its own. The files are cut down per target
with `cargo fuzz cmin` afterwards (see seed.sh), so this script keeps anything plausible.

  python3 fuzz/seed_formats.py [--std DIR_WITH_std_*.cbi]
"""
import hashlib
import pathlib
import re
import shutil
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
FUZZ = ROOT / "fuzz"

ESC = {"n": "\n", "r": "\r", "t": "\t", "0": "\0", '"': '"', "\\": "\\", "'": "'"}


def unescape(body):
    out = []
    i = 0
    while i < len(body):
        c = body[i]
        if c == "\\" and i + 1 < len(body):
            n = body[i + 1]
            if n in ESC:
                out.append(ESC[n])
                i += 2
                continue
            if n == "x" and i + 3 < len(body):
                try:
                    out.append(chr(int(body[i + 2 : i + 4], 16)))
                    i += 4
                    continue
                except ValueError:
                    pass
            if n == "u" and body[i + 2 : i + 3] == "{":
                end = body.find("}", i)
                try:
                    out.append(chr(int(body[i + 3 : end], 16)))
                    i = end + 1
                    continue
                except ValueError:
                    pass
            if n == "\n":  # a Rust line continuation
                i += 2
                while i < len(body) and body[i] in " \t\n":
                    i += 1
                continue
        out.append(c)
        i += 1
    return "".join(out)


RAW3 = re.compile(r'r"""(.*?)"""', re.S)
RAW_HASH = re.compile(r'r#+"(.*?)"#+', re.S)
PLAIN = re.compile(r'"((?:[^"\\\n]|\\.|\\\n)*)"')


def literals(text):
    for m in RAW3.finditer(text):
        yield m.group(1)
    for m in RAW_HASH.finditer(text):
        yield m.group(1)
    stripped = RAW3.sub("", text)
    stripped = RAW_HASH.sub("", stripped)
    for m in PLAIN.finditer(stripped):
        yield unescape(m.group(1))


def fences(path):
    text = path.read_text()
    for m in re.finditer(r"```[a-z]*\n(.*?)```", text, re.S):
        yield m.group(1)


def keep(out, name, data, lo=2, hi=900):
    b = data.encode("utf-8", "surrogatepass") if isinstance(data, str) else data
    if lo <= len(b) <= hi:
        out.setdefault(name, set()).add(b)


def main():
    std = None
    if "--std" in sys.argv:
        std = pathlib.Path(sys.argv[sys.argv.index("--std") + 1])
    seeds = {}
    gold = sorted((ROOT / "tests/golden").rglob("*.colibri"))
    rust = sorted((ROOT / "crates/colibri-std").rglob("*.rs"))
    for p in gold + rust + sorted((ROOT / "crates/colibri-std/tests").rglob("*.colibri")):
        text = p.read_text(errors="replace")
        for lit in literals(text):
            s = lit.strip("\n") if "\n" in lit and not lit.startswith("GET") else lit
            if p.name.startswith(("json", "vec_json")) or "json" in p.name:
                if s[:1] in '{["0123456789-tfn' and re.search(r'[\[{"]', s):
                    keep(seeds, "json_decode", s, hi=600)
            if "toml" in p.name:
                if re.search(r"^\s*(\[[\w.\"' -]+\]|[\w\"'.-]+\s*=)", s, re.M):
                    keep(seeds, "toml_decode", lit, hi=900)
            if "HTTP/1." in lit and ("\r\n" in lit or lit.startswith(("GET", "POST", "HEAD", "PUT"))):
                keep(seeds, "httpd", lit, hi=1500)
    for name in ("json", "toml"):
        for block in fences(ROOT / "guide/std" / f"{name}.md"):
            # The samples are Colibri; their string literals are the inputs.
            for lit in literals(block):
                if name == "json" and lit[:1] in '{["' and len(lit) > 1:
                    keep(seeds, "json_decode", lit, hi=600)
                if name == "toml" and re.search(r"[\w\"]\s*=", lit):
                    keep(seeds, "toml_decode", lit, hi=900)
    # Requests of the guide.
    for p in [ROOT / "guide/std/httpd.md"]:
        for block in fences(p):
            for lit in literals(block):
                if "HTTP/1." in lit:
                    keep(seeds, "httpd", lit, hi=1500)
    # Interface files.
    for p in sorted(ROOT.rglob("*.cbi")):
        if "target" not in p.parts and "fuzz" not in p.parts:
            keep(seeds, "cbi", p.read_bytes(), hi=20000)
    if std:
        for p in sorted(std.glob("std_*.cbi")):
            keep(seeds, "cbi", p.read_bytes(), hi=20000)
    for text in CBI_SAMPLES:
        keep(seeds, "cbi", text, hi=20000)
    for text in HTTP_SAMPLES:
        keep(seeds, "httpd", text, hi=1500)
    for text in JSON_SAMPLES:
        keep(seeds, "json_decode", text)
    for text in TOML_SAMPLES:
        keep(seeds, "toml_decode", text)
    seeds["ws_frames"] = ws_seeds()

    for target, items in seeds.items():
        d = FUZZ / f"seeds-{target}"
        # The interface texts of the standard modules come from a Rust printer (`--std`), so what an
        # earlier run kept stays when this one is not given them.
        if d.exists() and not (target == "cbi" and not std):
            shutil.rmtree(d)
        d.mkdir(parents=True, exist_ok=True)
        for b in sorted(items):
            (d / hashlib.sha1(b).hexdigest()).write_bytes(b)
        print(f"seeds-{target}: {len(items)} files, {sum(map(len, items))} bytes")


# Documents of the types of `src/decode.colibri` (`Cfg`, `Tree`, `Shape`, `Expr`, `Boxed`), which no
# golden has: the goldens' own types are other ones, so what they give reaches the typed paths only
# by luck.
JSON_SAMPLES = [
    '{"title":"t","count":-3,"big":18446744073709551615,"small":255,"ratio":1.5,"half":0.1,'
    '"flag":true,"letter":"q","mode":"Hard","tags":["a","b"],"limits":{"x":1},"pair":[1,"z"],'
    '"inner":{"a":2,"b":"s"},"maybe":null,"shapes":["Point",{"Circle":1.5},{"Rect":[1.0,2.0]},'
    '{"Named":{"w":1,"h":2}},{"Label":{"text":"t","tag":null}}],"any":{"k":[1,2.5,null]},'
    '"x-y":4,"skipped":9}',
    '[{"title":"a","count":1,"big":2,"small":3,"ratio":4,"half":5,"flag":false,"letter":"x"}]',
    '{"a":{"a":1},"b":{"b":"x"},"c":{}}',
    '{"Add":[{"Num":1},{"Neg":{"Num":-2}}]}',
    '{"name":"root","kids":[{"name":"k","kids":[]},{"name":"l"}]}',
    '{"Full":3}',
    '[{"Full":null},"Empty",{"Full":"s"}]',
    '[1,"two",true]',
    '[1,null,3]',
    '{"a":[1.5,2],"b":[]}',
    '"Circle"',
    '{"Circle":"big"}',
    '18446744073709551616',
    '-0.0',
    '1e999',
    '"\\ud83d\\ude00"',
    '{"title":"t","unknown":{"deep":[1,2,{"x":null}]}}',
]

TOML_SAMPLES = [
    'title = "t"\ncount = -3\nbig = 18446744073709551615\nsmall = 255\nratio = 1.5\nhalf = 0.1\n'
    'flag = true\nletter = "q"\nmode = "Hard"\ntags = ["a", "b"]\npair = [1, "z"]\n'
    'shapes = ["Point", { Circle = 1.5 }, { Rect = [1.0, 2.0] }, { Named = { w = 1, h = 2 } }]\n'
    '"x-y" = 4\n\n[limits]\nx = 1\n\n[inner]\na = 2\nb = "s"\n\n[any]\nk = [1, 2.5]\n',
    'a = 1\nb = "x"\n',
    'name = "root"\n[[kids]]\nname = "k"\n[[kids]]\nname = "l"\n',
    '[a]\na = 1\n[b]\nb = "x"\n[c]\n',
    '[a]\nCircle = 1.5\n[b]\nPoint = 0\n',
    'when = 1979-05-27T07:32:00Z\nd = 1979-05-27\nt = 07:32:00\n',
    'x = nan\ny = inf\nz = -0.0\n',
    'x = 0x1F\ny = 0o17\nz = 0b101\nw = 1_000\n',
    'big = 9223372036854775808\n',
    'a.b.c = 1\n[a.d]\ne = [[1], ["x"]]\n',
    's = """\\\nmulti\nline"""\nt = \'lit\'\n',
]


# Interfaces with what the generated files of the repository do not have: strings with escapes (in
# `@deprecated`, `@name` and defaults), defaults of each kind, enums with data, a class with
# methods. The hash is left wrong: the target puts the right one in (see `fuzz_targets/cbi.rs`).
CBI_SAMPLES = [
    "// Generated by colibri-runtime; do not edit.\n"
    '@interface(format = 1, module = "game", hash = "0000000000000000", caps = ["fs"], uses = ["std.json"])\n'
    '/// Says \"hi\".\n'
    '@deprecated("use `greet2` \\"now\\" \\{not\\} a\\tb\\n") fn greet(name: str = "a \\"b\\" \\{c\\}") -> str\n'
    "@requires(fs) @positional fn load(a: str, b: int = -3, c: float = 0.5, d: bool = true) -> Result[Bytes]\n"
    'struct Vec3 { x: float = 0.0, y: float, @deprecated("old") z: float = 1.5, tag: str? = none, name: str = "\\\\" }\n'
    "enum Shape { Circle(float), Rect(w: float, h: float), Point }\n"
    "@host class Sprite {}\n"
    "impl Sprite {\n"
    "    fn new(path: str) -> Sprite\n"
    "    fn move_by(self, dx: float, dy: float = 0.0)\n"
    "    @requires(fs) fn save(self, path: str) -> Result[()]\n"
    "}\n"
    "type Value = json.Value\n",
]


# Requests with a body over the limit of the probe (24 bytes: see `probe_options` in
# `src/httpd_probe.colibri`), one with a body of that length, and the framings: the goldens' requests
# are for a server with its default limits (10 MiB).
HTTP_SAMPLES = [
    "POST /items HTTP/1.1\r\nHost: x\r\nContent-Length: 40\r\n\r\n" + "b" * 40,
    "POST /items HTTP/1.1\r\nHost: x\r\nContent-Length: 24\r\n\r\n" + "b" * 24,
    "POST /items HTTP/1.1\r\nHost: x\r\nContent-Length: 30\r\n\r\n" + "b" * 10,
    "POST /items HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n"
    "10\r\n" + "c" * 16 + "\r\n10\r\n" + "d" * 16 + "\r\n0\r\n\r\n",
    "POST /items HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n"
    "5;a=b\r\nhello\r\n0\r\nTrailer: v\r\n\r\n",
    "GET /files/a/b%2Fc?x=%41&y=&x=2 HTTP/1.1\r\nHost: example.test:80\r\nExpect: 100-continue\r\n\r\n",
    "GET http://example.test/items/7 HTTP/1.0\r\n\r\n",
    "\r\n\r\nGET / HTTP/1.1\r\nHost: x\r\nA: 1\r\nB: 2\r\nC: 3\r\nD: 4\r\nE: 5\r\n\r\n",
]


def frame(opcode, payload, fin=True, key=None):
    first = (0x80 if fin else 0) | opcode
    n = len(payload)
    flag = 0x80 if key else 0
    if n < 126:
        head = bytes([first, flag | n])
    elif n < 65536:
        head = bytes([first, flag | 126]) + n.to_bytes(2, "big")
    else:
        head = bytes([first, flag | 127]) + n.to_bytes(8, "big")
    if key:
        head += bytes(key)
        payload = bytes(b ^ key[i % 4] for i, b in enumerate(payload))
    return head + payload


def ws_seeds():
    """Streams: first byte = choices (bit 0 client; bits 1-3 frame limit; bits 4-6 message limit)."""
    k = [0x37, 0xFA, 0x21, 0x3D]
    out = set()
    for client in (0, 1):
        key = None if client else k
        for limit in (2, 4):  # 1000 and 70000 bytes frames
            for room in (2, 3):
                head = bytes([client | (limit << 1) | (room << 4)])
                out.add(head + frame(1, b"hello", key=key))
                out.add(head + frame(2, bytes(range(200)), key=key))
                out.add(head + frame(1, b"Hel", fin=False, key=key) + frame(0, b"lo", key=key))
                out.add(head + frame(9, b"ping", key=key) + frame(10, b"", key=key))
                out.add(head + frame(8, (1000).to_bytes(2, "big") + b"bye", key=key))
                out.add(head + frame(8, b"", key=key))
                out.add(head + frame(8, b"\x03", key=key))
                out.add(head + frame(1, "é😀".encode(), key=key))
                out.add(head + frame(1, b"x" * 300, key=key))
                out.add(head + frame(1, b"x" * 70000, key=key)[:400])
                out.add(head + frame(9, b"x" * 126, key=key))
                out.add(head + frame(0, b"", fin=False, key=key))
        out.add(bytes([client]) + b"\x81\x7e\x00\x05hello")
        out.add(bytes([client]) + b"\x81\x7f" + (1 << 63).to_bytes(8, "big"))
        out.add(bytes([client]) + b"\xf1\x00")
        out.add(bytes([client]) + b"\x83\x00")
    out.add(bytes([0]) + b"dGhlIHNhbXBsZSBub25jZQ==")
    return {b for b in out if len(b) <= 800}


main()
