//! The documentation of the modules written in Rust, one line of the table for each constant,
//! type, field, variant, function and method: the text `colibri doc --std` puts on the pages of
//! `guide/std`.
//!
//! This is a table of its own and not part of the registrations, for two reasons. The
//! interface text of a module (what the checker reads, and what the hash of an interface
//! covers) is made from the registrations, so a doc kept there would change the hash of every
//! interface whenever a sentence changed, and a binding generated from one would be stale for no
//! reason. And the registrations run in every program that imports the module, while the docs
//! are read by one tool, so they are not paid for in the memory of a running program.
//!
//! A key is `Name` for a constant, a function or a type, and `Type.member` for a field, a
//! variant or a method (`Error.NotFound`, `File.read_line`). The generator refuses a module
//! with an item that has no entry, and an entry for an item that does not exist, so the table
//! cannot drift from the interfaces.

/// The documentation of `module` (`"fs"`), as `(key, text)` pairs; empty for a module that is
/// not written in Rust. The text is Markdown, and a line of it is a line of the doc comment.
pub fn docs(module: &str) -> &'static [(&'static str, &'static str)] {
    match module {
        "io" => IO,
        "fs" => FS,
        "path" => PATH,
        "os" => OS,
        "math" => MATH,
        "rand" => RAND,
        "time" => TIME,
        "str" => STR,
        "json" => JSON,
        "regex" => REGEX,
        "http" => HTTP,
        "args" => ARGS,
        "process" => PROCESS,
        "net" => NET,
        "websocket" => WEBSOCKET,
        "datetime" => DATETIME,
        "base64" => BASE64,
        "hex" => HEX,
        "hash" => HASH,
        "csv" => CSV,
        "toml" => TOML,
        "assets" => ASSETS,
        "log" => LOG,
        "url" => URL,
        "gzip" => GZIP,
        "zip" => ZIP,
        "term" => TERM,
        _ => &[],
    }
}

type Table = &'static [(&'static str, &'static str)];

const IO: Table = &[
    ("Error", "Why reading standard input failed."),
    ("Error.InvalidData", "The input is not valid UTF-8 text."),
    ("Error.Other", "Any other failure to read."),
    (
        "write",
        "Writes `text` to standard output with no newline added (`print` adds one).",
    ),
    (
        "flush",
        "Writes out what standard output (and standard error) hold back, so that a partial line, a prompt or a progress bar shows now. Output is buffered until a newline, until the program ends or until a read of standard input waits, so call `flush` after `write` when something else (a person, a pipe's reader) must see the text while the program goes on.",
    ),
    (
        "eprint",
        "Writes `text` to standard error with no newline added.",
    ),
    ("eprintln", "Writes `text` and a newline to standard error."),
    (
        "read_line",
        "Reads the next line of standard input without its line ending (`\\n` or `\\r\\n`). Gives `none` at the end of the input. Only the coroutine that reads waits: the others run meanwhile, as they do while a `Stream` of `process` or `http` is read. Standard output is flushed first, so a prompt written with `write` shows. A read that is cancelled while it waits takes no input with it. A thread task reads the same standard input as `main`, through the one reader the process has: its read suspends only its own coroutine, and two reads (on any threads) never get the same bytes. (A host that gave `main` an input of its own gives thread tasks an empty one, unless it chose another for them.)",
    ),
    (
        "read_all",
        "Reads everything that is left of standard input as text. Only the coroutine that reads waits (see `read_line`).",
    ),
    (
        "read_all_bytes",
        "Reads everything that is left of standard input as `Bytes`, whatever it holds: gzip data, an image, text in another encoding. Use it where `read_all` would fail with `Error.InvalidData`. Only the coroutine that reads waits (see `read_line`).",
    ),
];

const FS: Table = &[
    (
        "Error",
        "Why an `fs` function failed: what a program branches on. The message of the error says what was attempted and why it failed.",
    ),
    ("Error.NotFound", "The file or folder is not there."),
    ("Error.PermissionDenied", "The system does not allow it."),
    ("Error.AlreadyExists", "The path exists already."),
    (
        "Error.NotADirectory",
        "A part of the path that must be a folder is not one.",
    ),
    (
        "Error.IsADirectory",
        "The path is a folder where a file is needed.",
    ),
    (
        "Error.DirectoryNotEmpty",
        "The folder still has something in it.",
    ),
    (
        "Error.InvalidData",
        "The file is not valid UTF-8 text (read it with `read_bytes`).",
    ),
    ("Error.Closed", "The `File` was closed."),
    (
        "Error.WrongMode",
        "Reading a file opened for writing, writing one opened for reading, or seeking in one opened for appending.",
    ),
    (
        "Error.Other",
        "Any other failure, with the system's own wording.",
    ),
    (
        "Stat",
        "What `stat` reports about a path: one look at it, with times in seconds since the Unix epoch.",
    ),
    (
        "Stat.kind",
        "`\"file\"`, `\"dir\"`, `\"symlink\"` or `\"other\"`.",
    ),
    ("Stat.size", "The size in bytes."),
    ("Stat.modified", "The time of the last change."),
    (
        "Stat.created",
        "The time of creation, or `none` where the system or the file system does not record it.",
    ),
    ("Stat.readonly", "Whether the file is read-only."),
    (
        "File",
        "A file opened for reading (`open`) or for writing (`create`, `open_append`), read and written piece by piece. A handle does one of the two. The methods wait without blocking other coroutines, and calls on one handle are served in the order they were made. A `File` that is no longer used is flushed and closed, but an error then has nowhere to go: call `close`, best in a `defer`, to see it.",
    ),
    (
        "File.read_line",
        "The next line without its line ending, or `none` at the end of the file. A line that is not UTF-8 text is `Error.InvalidData`.",
    ),
    (
        "File.read",
        "Up to `n` bytes: fewer only at the end of the file, and none (empty `Bytes`) at the end.",
    ),
    (
        "File.read_all",
        "Everything from the current position to the end of the file.",
    ),
    ("File.write", "Writes `text` at the current position."),
    ("File.write_bytes", "Writes `data` at the current position."),
    ("File.flush", "Pushes what is buffered to the file."),
    (
        "File.seek",
        "Moves to `pos` bytes from the start of the file. A file opened for appending cannot seek.",
    ),
    (
        "File.seek_end",
        "Moves to `offset` bytes from the end of the file and returns the new position. A file opened for appending cannot seek.",
    ),
    ("File.len", "The size of the open file in bytes."),
    (
        "File.position",
        "The number of bytes from the start of the file where the next read or write happens.",
    ),
    (
        "File.close",
        "Flushes and closes the file, and reports a flush that failed. Closing twice is fine; any other use of a closed file is `Error.Closed`.",
    ),
    (
        "read",
        "Reads the whole file as text. The thread waits until it is done: other coroutines get no turn (use `open` for that). Under a memory limit the read asks the limit as the bytes arrive, so a file with no end (a device) fails with the limit instead of filling the memory; the bytes read are charged to the instruction budget.",
    ),
    (
        "read_bytes",
        "Reads the whole file as `Bytes`, as `read` does.",
    ),
    (
        "write",
        "Writes `text` as the whole content of the file, creating it or replacing what it held.",
    ),
    (
        "write_bytes",
        "Writes `data` as the whole content of the file, creating it or replacing what it held.",
    ),
    (
        "append",
        "Adds `text` at the end of the file, which is created when it is missing.",
    ),
    (
        "append_bytes",
        "Adds `data` at the end of the file, which is created when it is missing.",
    ),
    (
        "exists",
        "Whether anything is at the path. A symbolic link is followed, so a link to nothing is `false`.",
    ),
    ("is_file", "Whether the path is a file."),
    ("is_dir", "Whether the path is a folder."),
    (
        "list",
        "The names (not paths) of what is in the folder, sorted, so the order is the same on every system.",
    ),
    (
        "create_dir",
        "Makes the folder and the folders above it that are missing, like `mkdir -p`. A folder that exists is fine.",
    ),
    (
        "make_temp_dir",
        "Makes a new, empty folder under `os.temp_dir()` and gives its path. The name is `prefix` and 16 random hex digits, so two calls, from this program or another, never give the same folder; on Unix only the owner may enter it. The prefix has no `/` or `\\`. The folder is not removed for you: `fs.remove_tree` it when done.",
    ),
    ("remove", "Removes a file."),
    (
        "remove_dir",
        "Removes an empty folder. A folder with something in it is `Error.DirectoryNotEmpty`; `remove_tree` removes it with its contents.",
    ),
    (
        "remove_tree",
        "Removes a folder and everything in it. There is no way back.",
    ),
    (
        "walk",
        "Everything below the folder, files and folders, as paths relative to it with `/`, sorted. Symbolic links are listed and not entered.",
    ),
    (
        "stat",
        "Looks at the path. A symbolic link is described itself (`kind` is `\"symlink\"`), not followed.",
    ),
    (
        "stat_follow",
        "Like `stat`, but a symbolic link is followed: the answer is about its target, and a link to nothing is an error.",
    ),
    (
        "set_modified",
        "Sets the time of the last change, in seconds since the Unix epoch.",
    ),
    (
        "copy",
        "Copies the file `from` to `to`, replacing `to` when it exists.",
    ),
    (
        "copy_tree",
        "Copies the folder `from`, with everything in it, to the folder `to`. A `to` that does not exist is made, with the folders above it that are missing; one that exists is merged into: a file replaces a file of the same name, and what `from` does not have is left alone. A symbolic link inside `from` is copied as a link, with the same target text, and never followed, so a link that points out of the tree still does, and a link to nothing stays a link to nothing; it replaces a file or link of that name, and a link already in `to` is replaced by what is copied, never written through. File permissions are copied; whether modification times are depends on the system. `from` that is not a folder, or `to` that is a file, is `Error.NotADirectory`; a `to` that is `from` or inside it is `Error.Other`. The copy is not undone when it fails: what was copied before the failure stays. A name that is a folder on one side and a file on the other is an error.",
    ),
    (
        "symlink",
        "Makes `link` a symbolic link that holds the text `target`. The target need not exist, and a relative one is relative to the folder of the link, not to the program's. A `link` that exists, even as a link to nothing, is `Error.AlreadyExists`. On Windows a link to a folder and a link to a file are different things: the kind follows what `target` is when the link is made (a target that does not exist yet makes a file link), and making either needs administrator rights or Developer Mode; an account without them gets `Error.PermissionDenied` with a message that says so, and a program that must run there should be ready for it.",
    ),
    (
        "rename",
        "Moves `from` to `to`, a file or a folder. When `from` is a file and `to` is an existing file, `to` is replaced, on Linux, macOS and Windows alike (Windows asks for `MOVEFILE_REPLACE_EXISTING`, which the standard library does), so writing a temporary file next to the target and renaming it over the target is how to save a file in one step: a reader sees the old file or the new one. Keep both in the same folder, or at least on the same volume: a move between volumes is an error, it does not copy. What is not promised: a file over an existing folder, or a folder over a non-empty folder, is an error, and a folder over an empty folder depends on the system. A file that another program holds open may refuse to be replaced on Windows (`fs.Error.PermissionDenied`).",
    ),
    ("open", "Opens a file for reading, piece by piece."),
    (
        "create",
        "Creates a file, or empties an existing one, for writing.",
    ),
    (
        "open_append",
        "Opens a file for writing at its end, creating it when it is missing.",
    ),
];

const PATH: Table = &[
    (
        "join",
        "Joins two parts of a path with `/`. A second part that is absolute replaces the first (on Windows `join(\"D:/work\", \"C:\\\\dir\")` is `C:/dir`), and an empty part leaves the other as it is.",
    ),
    (
        "file_name",
        "The last part of the path, or `none` when there is none.",
    ),
    (
        "stem",
        "The file name without its extension, or `none`. A leading dot belongs to the stem: the stem of `.gitignore` is `.gitignore`.",
    ),
    (
        "ext",
        "The extension of the file name without the dot, or `none`.",
    ),
    (
        "with_ext",
        "The path with the extension of its file name replaced by `ext`, given with or without the dot. An empty `ext` removes the extension.",
    ),
    (
        "parent",
        "The path without its last part, or `none` for a path that has no parent (`parent(\"a\")` is the empty text).",
    ),
    (
        "is_absolute",
        "Whether the path starts at a root: `/` everywhere, and on Windows a drive (`C:/` or `C:\\`) or a share (`//host/share` or `\\\\host\\share`) too. `C:` and `C:x` are relative to the drive's current folder and are not absolute.",
    ),
    (
        "from_native",
        "Turns a path as the system writes it (`C:\\dir\\file` on Windows) into the form every program here uses, with `/`: on Windows every `\\` becomes `/` and the `\\\\?\\` prefix of a verbatim path is dropped; elsewhere the text is returned as it is, since `\\` is an ordinary character of a Unix name. The other functions of this module read a Windows path already, so this is for a program that wants the conversion itself, to compare or store the path.",
    ),
    (
        "to_native",
        "Turns a path in the form of this module into the system's own spelling, for something that wants it (a command line, a file dialog): on Windows every `/` becomes `\\` (`C:/dir/file` is `C:\\dir\\file`); elsewhere the text is returned as it is. `from_native` is its reverse.",
    ),
    (
        "normalize",
        "Removes `.` parts and repeated slashes and resolves `..` parts, looking at the text only. A `..` that has nothing to remove stays in a relative path and disappears from an absolute one. An empty result is `.`.",
    ),
    (
        "split",
        "The names in the path, without empty pieces: `split(\"a//b/\")` is `[\"a\", \"b\"]`. On Windows a drive or share root comes first, as `C:/`.",
    ),
];

const OS: Table = &[
    ("Error", "Why an `os` function failed."),
    ("Error.NotFound", "What was asked for is not there."),
    ("Error.PermissionDenied", "The system does not allow it."),
    ("Error.Other", "Any other failure."),
    (
        "env",
        "The value of an environment variable, or `none` when it is not set.",
    ),
    (
        "vars",
        "Every environment variable, sorted by name so that the order is the same on every run.",
    ),
    (
        "set_env",
        "Sets a variable for this program: `os.env` and `os.vars` give the new value from then on, and the programs it starts (`process`) get it. It changes the program's own view only: the environment of the operating-system process, which other programs and the shell that started it see, is not touched, and a thread task does not see it: it starts from the environment of the process, not from the `set_env` calls of the code that started it.",
    ),
    (
        "unset_env",
        "Removes a variable for this program, as `set_env` sets one: `os.env` gives `none` and `os.vars` leaves it out from then on, and the programs it starts (`process`) do not get it, even when the process's own environment has it (a later `set_env` brings it back). It changes the program's own view only: the environment of the operating-system process is not touched, and a thread task does not see it. Unsetting a variable that is not set does nothing.",
    ),
    (
        "args",
        "The arguments of the program: what the host handed it, in order. The module `args` has a parser for them.",
    ),
    ("temp_dir", "The folder for temporary files."),
    ("cwd", "The current folder."),
    (
        "exe_path",
        "The path of the running executable, as the system reports it (a link is followed on Linux). It is the process's own file, whatever the program is: for a program started with `colibri run` or `colibri test` it is the `colibri` tool itself (or the project runner it delegates to), and for an application that embeds the language it is the application. For the folder of the program use `program_dir`, which is also the executable's folder in a program made by `colibri build` (that executable is the program). An error if the system cannot say.",
    ),
    (
        "program_dir",
        "The folder the program lives in, as an absolute path, so that it can load files that sit next to it whatever `cwd` is. What it is depends on how the program was started: `colibri run` and `colibri test` of a package give the package folder, of a script the folder that holds the script; an executable made by `colibri build` gives the folder of the executable (the sources are inside it, not on disk); a thread task sees the same folder as `main`. A program without a folder gets `os.Error.NotFound`: the REPL, and an application that embeds the language and did not set `StdConfig.program_dir`. Files that `[build] assets` lists are read with `assets`, which also works in a built executable; `program_dir` is for the files that are not packed.",
    ),
    (
        "cpu_count",
        "The number of threads this program can run at once, at least 1: what the system lets the process use (the CPU affinity and the container's CPU limit), which can be less than the machine has. A program that starts tasks for a fixed amount of work can size its pool from it.",
    ),
    (
        "pid",
        "The id of the running process, as the operating system numbers it (the same number `ps` or the task manager shows), for a PID file or a log line. It works on every system and needs no capability. A program started by `process` has its own id, which `Child.id()` gives.",
    ),
    (
        "platform",
        "The name of the system the program runs on: `\"linux\"`, `\"macos\"`, `\"windows\"` and so on.",
    ),
    (
        "interrupted",
        "A new channel of the termination signals of the process, each as a string: `\"interrupt\"` (Ctrl-C, `SIGINT`) or `\"terminate\"` (`SIGTERM`; on Windows the console's close, logoff and shutdown events). Until the first call Ctrl-C ends the process at once, as it always did. The first call installs the handler, and from then on a signal waits in the channel (`recv`, `try_recv`, `task.select`) instead of ending the program, so a service can stop its work and return from `main` with its `defer`s and `Drop` hooks run. Every call returns a channel of its own, and a signal goes to all of them. A coroutine that only waits for it does not keep the program alive. A signal less than 300 ms after the last one is taken for the same Ctrl-C and dropped. A later signal is put in the channel like the first, so a program may take Ctrl-C more than once (to cancel a job, say); but a signal that comes while an earlier one still lies untaken in a channel (the program is busy or does not listen) ends the process at once, with exit code 130 for `SIGINT` and 143 for `SIGTERM` and no `defer`s. When the program holds no open channel any more, a signal ends the process as it would without a handler. Only the main program may call it, not a thread task (pass the channel to the task). The `colibri` tool turns this on; an application that embeds the language keeps its signals, and gets a channel that never receives anything (`StdConfig.signals`; so does `colibri test`, where a `recv()` on it with nothing else to run waits for ever).",
    ),
    (
        "exit",
        "Ends the program with the exit code. The `defer`s and `Drop` hooks run first, as they do for a panic.",
    ),
];

const MATH: Table = &[
    (
        "PI",
        "The ratio of a circle's circumference to its diameter.",
    ),
    ("TAU", "Twice `PI`, one full turn in radians."),
    ("E", "The base of the natural logarithm."),
    ("SQRT2", "The square root of 2."),
    ("LN2", "The natural logarithm of 2."),
    ("LN10", "The natural logarithm of 10."),
    (
        "sin",
        "The sine of `x`, in radians. Also `x.sin()` on a `float`.",
    ),
    (
        "cos",
        "The cosine of `x`, in radians. Also `x.cos()` on a `float`.",
    ),
    (
        "tan",
        "The tangent of `x`, in radians. Also `x.tan()` on a `float`.",
    ),
    (
        "asin",
        "The arc sine of `x`, in radians. Also `x.asin()` on a `float`.",
    ),
    (
        "acos",
        "The arc cosine of `x`, in radians. Also `x.acos()` on a `float`.",
    ),
    (
        "atan",
        "The arc tangent of `x`, in radians. Also `x.atan()` on a `float`.",
    ),
    (
        "sinh",
        "The hyperbolic sine of `x`. Also `x.sinh()` on a `float`.",
    ),
    (
        "cosh",
        "The hyperbolic cosine of `x`. Also `x.cosh()` on a `float`.",
    ),
    (
        "tanh",
        "The hyperbolic tangent of `x`. Also `x.tanh()` on a `float`.",
    ),
    (
        "exp",
        "`E` raised to the power `x`. Also `x.exp()` on a `float`.",
    ),
    (
        "exp2",
        "2 raised to the power `x`. Also `x.exp2()` on a `float`.",
    ),
    (
        "ln",
        "The natural logarithm of `x`. Also `x.ln()` on a `float`.",
    ),
    (
        "log2",
        "The base 2 logarithm of `x`. Also `x.log2()` on a `float`.",
    ),
    (
        "log10",
        "The base 10 logarithm of `x`. Also `x.log10()` on a `float`.",
    ),
    (
        "cbrt",
        "The cube root of `x`. Also `x.cbrt()` on a `float`.",
    ),
    (
        "sqrt",
        "The square root of `x`; `nan` for a negative number.",
    ),
    (
        "floor",
        "The largest whole number not above `x`, as a `float`.",
    ),
    (
        "ceil",
        "The smallest whole number not below `x`, as a `float`.",
    ),
    (
        "round",
        "The nearest whole number to `x`, as a `float`; halves go away from zero.",
    ),
    (
        "trunc",
        "`x` without its fractional part (toward zero), as a `float`. Also `x.trunc()` on a `float`.",
    ),
    ("fract", "The fractional part of `x`: `x - trunc(x)`."),
    ("radians", "`x` degrees as radians."),
    ("degrees", "`x` radians as degrees."),
    (
        "signf",
        "`1.0` for a positive `x`, `-1.0` for a negative one, and zero (and `nan`) as they are.",
    ),
    (
        "atan2",
        "The angle of the point `(x, y)` from the x axis, in radians, between `-PI` and `PI`. Also `y.atan2(x)` on a `float`.",
    ),
    (
        "pow",
        "`x` raised to the power `y`. Also `x.pow(y)` on a `float`.",
    ),
    (
        "hypot",
        "The length of the hypotenuse, `sqrt(x * x + y * y)`. Also `x.hypot(y)` on a `float`.",
    ),
    ("log", "The logarithm of `x` to the given `base`."),
    (
        "lerp",
        "The point between `a` and `b` at `t`: `a` at `0.0`, `b` at `1.0`. `t` is not limited to that range.",
    ),
    ("is_nan", "Whether `x` is not a number."),
    ("is_finite", "Whether `x` is neither infinite nor `nan`."),
    (
        "clampf",
        "`x` limited to the range from `lo` to `hi`. A `lo` above `hi` is a panic.",
    ),
    ("min", "The smaller of two `int`s."),
    ("max", "The larger of two `int`s."),
    (
        "clamp",
        "`x` limited to the range from `lo` to `hi`, for `int`s. A `lo` above `hi` is a panic.",
    ),
    (
        "abs",
        "The absolute value of an `int`. The most negative `int` has none, and is a panic.",
    ),
    (
        "sign",
        "`1`, `-1` or `0` for a positive, a negative or a zero `int`.",
    ),
    (
        "floor_div",
        "The quotient of `a` by `b` rounded down, so that `floor_div(-7, 2)` is `-4`. A `b` of zero is a panic.",
    ),
    (
        "floor_mod",
        "The remainder that goes with `floor_div`: it has the sign of `b`, so `floor_mod(-7, 2)` is `1`. A `b` of zero is a panic.",
    ),
    (
        "gcd",
        "The greatest common divisor of two `int`s; never negative.",
    ),
    (
        "to_bits",
        "The 64 bits of `x` as an IEEE 754 binary64 number, as a `u64`: exact, so `-0.0` and the payload of a `nan` are kept.",
    ),
    (
        "from_bits",
        "The `float` whose IEEE 754 binary64 bits are `bits`; the inverse of `to_bits`.",
    ),
    (
        "f32_to_bits",
        "The 32 bits of an `f32` as an IEEE 754 binary32 number, as a `u32`: exact, so `-0.0` and the payload of a `nan` are kept.",
    ),
    (
        "f32_from_bits",
        "The `f32` whose IEEE 754 binary32 bits are `bits`; the inverse of `f32_to_bits`.",
    ),
];

const RAND: Table = &[
    (
        "Rng",
        "A random number generator of your own, independent of the one the module's functions share. The same seed gives the same sequence on every system and in every release. `rand` is a fast, non-cryptographic PRNG (not for passwords, keys, or security tokens).",
    ),
    (
        "Rng.new",
        "A generator for `seed`. Any seed is fine, zero included.",
    ),
    (
        "Rng.int",
        "An `int` from `lo` up to but not including `hi`. An empty range (`lo` not below `hi`) is a panic.",
    ),
    (
        "Rng.float",
        "A `float` from `0.0` up to but not including `1.0`.",
    ),
    (
        "Rng.bool",
        "`true` or `false`, each as likely as the other.",
    ),
    (
        "Rng.chance",
        "`true` with probability `p`: always for a `p` of 1 or more, never for 0 or less.",
    ),
    (
        "seed",
        "Replaces the shared generator with one made from `seed`, so that the sequence from here on repeats.",
    ),
    (
        "int",
        "An `int` from `lo` up to but not including `hi`, from the shared generator. An empty range is a panic.",
    ),
    (
        "float",
        "A `float` from `0.0` up to but not including `1.0`.",
    ),
    ("bool", "`true` or `false`, each as likely as the other."),
    ("chance", "`true` with probability `p`."),
    (
        "choice",
        "One of the items picked at random, or `none` for an empty list.",
    ),
    (
        "shuffled",
        "A new list with the same items in a random order. The list given is not changed.",
    ),
];

const TIME: Table = &[
    (
        "now",
        "Seconds since the program started, as a `float`, from a clock that never goes back: `time.now() - last` is the time that passed.",
    ),
    (
        "monotonic",
        "The same clock in whole nanoseconds, for measuring without rounding.",
    ),
    (
        "unix",
        "The wall clock: seconds since 1 January 1970 UTC. It can jump when the system's clock is set, so measure intervals with `now`.",
    ),
    (
        "sleep",
        "Holds the whole thread for `seconds`. In a coroutine use `wait`, which lets the others run. A thread task that sleeps here does not hold up the end of the program: the sleep ends within a fraction of a second after `main` has returned. Not part of a web build.",
    ),
];

const STR: Table = &[
    (
        "Error",
        "Why a text could not be read as a number or a `bool`.",
    ),
    ("Error.Empty", "The text is empty."),
    (
        "Error.Invalid",
        "The text is not written like the thing asked for.",
    ),
    (
        "Error.OutOfRange",
        "A whole number too big or too small for an `int`.",
    ),
    (
        "parse_int",
        "Reads a whole number in decimal. A leading `-` or `+` is allowed; spaces and anything else around the digits are not.",
    ),
    (
        "parse_int_radix",
        "Reads a whole number written in base `radix`, from 2 to 36 (digits `0-9` then `a-z`, either case). A leading `-` or `+` is allowed; a prefix like `0x` is not, and nor are spaces. A number that does not fit an `int` is `OutOfRange`. Another radix is a panic.",
    ),
    (
        "parse_float",
        "Reads a number with an optional fraction and exponent (`1.5`, `-2e3`, `.5`, `5.`), or `nan` or `inf`. Spaces around it are not allowed.",
    ),
    (
        "parse_bool",
        "Reads `true` or `false`, in lower case, and nothing else.",
    ),
    ("ord", "The number of a character in Unicode."),
    (
        "chr",
        "The character with that Unicode number, or `none` for a number that is no character (a surrogate, or past `0x10FFFF`).",
    ),
    (
        "lines",
        "Splits at line ends (`\\n` or `\\r\\n`) and leaves out the empty piece after a final line end. The same as the method `text.lines()`.",
    ),
    (
        "repeat",
        "`text` written `times` times. A negative count is a panic. The same as the method `text.repeat(times)`.",
    ),
    (
        "trim_start",
        "The text without the white space at its start. The same as the method `text.trim_start()`.",
    ),
    (
        "trim_end",
        "The text without the white space at its end. The same as the method `text.trim_end()`.",
    ),
    (
        "strip_prefix",
        "The text without `prefix` at its start, or `none` when it does not start with it. The same as the method `text.strip_prefix(prefix)`.",
    ),
    (
        "strip_suffix",
        "The text without `suffix` at its end, or `none` when it does not end with it. The same as the method `text.strip_suffix(suffix)`.",
    ),
];

const JSON: Table = &[
    ("Error", "Why encoding or decoding failed."),
    ("Error.Syntax", "The text is not JSON."),
    (
        "Error.Mismatch",
        "The JSON is fine but is not a value of the type asked for: a wrong kind of value, a missing field, a number out of range, an unknown variant.",
    ),
    (
        "Error.Unsupported",
        "The value or the type cannot be written as or read from JSON: a class, a function, a `nan`.",
    ),
    (
        "Value",
        "A JSON document of a shape the program does not know in advance. It cannot be matched: ask it with `get`, `at`, `kind` and the `as_` methods. A `Value` does not change; `==` compares two of them by what they hold, and printing one gives its JSON text.",
    ),
    ("Value.null", "The JSON `null`."),
    ("Value.bool", "A JSON `true` or `false`."),
    ("Value.int", "A JSON number that is a whole number."),
    (
        "Value.float",
        "A JSON number with a fraction. A `nan` or an infinity is accepted here and refused when it is written.",
    ),
    ("Value.str", "A JSON string."),
    ("Value.list", "A JSON array of the values."),
    (
        "Value.map",
        "A JSON object with the entries in the order of the map.",
    ),
    (
        "Value.to_json",
        "The compact JSON text of the value. A `nan` or an infinity in it is an error.",
    ),
    (
        "Value.kind",
        "What the value is: `\"null\"`, `\"bool\"`, `\"int\"`, `\"float\"`, `\"string\"`, `\"list\"` or `\"map\"`.",
    ),
    ("Value.is_null", "Whether the value is `null`."),
    (
        "Value.equals",
        "Whether the two values hold the same thing; the same as `==`.",
    ),
    (
        "Value.len",
        "The number of items of a list or entries of a map, and `0` for anything else.",
    ),
    (
        "Value.get",
        "The entry of a map with that key, or `none` when the value is not a map or has no such key.",
    ),
    (
        "Value.at",
        "The item of a list at that index, or `none` when the value is not a list or the index is outside it.",
    ),
    (
        "Value.keys",
        "The keys of a map in the order they were written; empty for anything else.",
    ),
    (
        "Value.as_str",
        "The text of a string, or `none` for another kind.",
    ),
    (
        "Value.as_int",
        "The number of an `int`, or `none` for another kind or a whole number too big for an `int`.",
    ),
    (
        "Value.as_float",
        "The number of a `float` or of an `int` (which may lose its last digits), or `none` for another kind.",
    ),
    (
        "Value.as_bool",
        "The `bool` of a boolean, or `none` for another kind.",
    ),
    (
        "Value.as_list",
        "The items of a list, or `none` for another kind.",
    ),
    (
        "Value.as_map",
        "The entries of a map, or `none` for another kind.",
    ),
    (
        "encode",
        "Writes any value as compact JSON text. A struct is an object with its field names (`@rename` changes one, `@skip` leaves one out, `@skip_none` leaves an optional one out while it is `none`), a `Map[str, V]` is an object, a list is an array, and an `enum` variant without data is its name as a string. When the host sets a memory limit on the `Vm`, a value of more than 1,000,000 elements (counted as written, so a list that holds the same list twice counts both) is an `Error.Unsupported` for `encode` and `pretty`, and the same cap applies to `==`, `hash` and `Value.equals` on a `json.Value`; with no memory limit there is no cap, but the elements are charged to the instruction budget a thousand at a time (and the text written, a step per 64 bytes), so a budget or a cancel stops a value that holds the same parts many times over.",
    ),
    ("pretty", "Like `encode`, indented over several lines."),
    (
        "schema",
        "The JSON Schema (draft 2020-12) of the JSON that `encode` writes and `decode[T]` reads, for the type `T` of the call: `json.schema[Player]()`. A struct is `{\"type\":\"object\",\"properties\":..,\"required\":[..],\"additionalProperties\":false}`: a field is required unless its type is optional (`T?`) or it has a default, its key is its `@rename`, a `@skip` field is left out, a `@skip_none` field has no `null` alternative (`encode` never writes one), and `@describe(\"text\")` is the `\"description\"`. `int` is `integer` (a sized integer such as `u8` adds `minimum` and `maximum`), `float` is `number`, `char` a string of one character, `List[T]` an `array` with `items`, a tuple an `array` with `prefixItems`, `Map[str, V]` an `object` with `additionalProperties`, `T?` is `anyOf` the schema of `T` and `null`, and `json.Value` is `{}`. An enum whose variants carry no data is `{\"enum\":[\"Red\",\"Green\"]}`; one with data is a `oneOf` of that list and an object with the single key of each variant that has data, as `decode` reads it. A type that contains itself is written once under `$defs` and used through `$ref`; every other type is written where it is used. `T` can be a type parameter of the generic function that calls `schema`, as for `decode`. A type with no JSON form (a class, `Bytes`, a `Set`, a `Map` whose keys are not `str`, an interface) is a panic that says which, and so is a type whose schema would have over a million nodes.",
    ),
    ("parse", "Reads JSON text into a `Value` without a type."),
    (
        "decode",
        "Reads JSON text as a value of the type `T`: `json.decode[Config](text)`. A field that is missing is `none` for an optional one and its default if it has one, and an error otherwise. `T` may be a type parameter of the generic function that calls `decode`: `fn read[T](text: str) -> Result[T] => json.decode[T](text)` reads the type its caller chose, `read[Config](text)`, however many generic functions, methods, closures or function values are between the two. Only a method that an interface calls (`impl Loader for Holder[T]`, or through a value of the interface) has no caller to learn `T` from, and `decode[T]` there is an error.",
    ),
    (
        "decode_strict",
        "Like `decode`, but a key that the type does not have is an `Error.Mismatch` instead of being dropped, so a misspelt key in a config file is found: `json.decode_strict[Config](text)`. The error gives the key, the place (`$.server`, `$.items[2]`), and the key it may be a typo of, or the keys the type has. A key counts as known under its `@rename` name, and a `@skip` field has none. The keys of a `Map` and the content of a `json.Value` field are not checked.",
    ),
];

const REGEX: Table = &[
    ("Error", "Why a pattern could not be compiled."),
    ("Error.Syntax", "The pattern is not valid."),
    (
        "Error.TooBig",
        "The compiled pattern would be over the size limit.",
    ),
    (
        "Captures",
        "The groups of one match. Group 0 is the whole match, and the groups of the pattern follow in the order of their opening parentheses.",
    ),
    ("Captures.len", "The number of groups, group 0 included."),
    (
        "Captures.get",
        "The text of group `index`, or `none` when there is no such group or it took no part in the match.",
    ),
    (
        "Captures.named",
        "The text of the group with that name, or `none`.",
    ),
    (
        "Captures.span",
        "Like `get`, with where the group is in the text.",
    ),
    (
        "Captures.named_span",
        "Like `named`, with where the group is in the text.",
    ),
    (
        "Match",
        "Where a pattern matched. The offsets are in bytes of the UTF-8 text, as for a slice of a string, so `s[m.start..m.end]` is `m.text`.",
    ),
    ("Match.text", "The matched text."),
    ("Match.start", "The offset of its first byte."),
    ("Match.end", "The offset after its last byte."),
    (
        "Regex",
        "A compiled pattern, from `compile`. The syntax is the one of the Rust `regex` crate; it takes time linear in the text and has no look-around and no back-references. Copies of a `Regex` share it, and compiled patterns are thread-safe: a `Regex` can be captured by `task.run`, returned from a task, sent through a `Channel`, or stored in `Shared` without recompiling.",
    ),
    (
        "Regex.is_match",
        "Whether the pattern matches anywhere in `s`.",
    ),
    ("Regex.find", "The first match in `s`, or `none`."),
    (
        "Regex.find_all",
        "Every match in `s`, from left to right, that does not overlap the one before.",
    ),
    (
        "Regex.captures",
        "The groups of the first match in `s`, or `none`.",
    ),
    (
        "Regex.replace",
        "`s` with the first match replaced. `$1`, `${1}`, `$name` and `${name}` in `replacement` are the groups, and `$$` is a dollar sign.",
    ),
    (
        "Regex.replace_all",
        "`s` with every match replaced, written like `replace`.",
    ),
    ("Regex.split", "The pieces of `s` between the matches."),
    ("Regex.pattern", "The text the pattern was made from."),
    ("compile", "Compiles a pattern."),
    (
        "escape",
        "`text` with every regex metacharacter backslash-escaped, so that a pattern made from it matches `text` literally, as Rust `regex::escape` does.",
    ),
];

const HTTP: Table = &[
    (
        "Error",
        "Why a request failed. A response with any status, `404` and `500` included, is not an error: its status is data.",
    ),
    (
        "Error.Timeout",
        "The request took longer than the timeout, or a read of a `Body` took longer than its `set_timeout` (the body is still usable then).",
    ),
    (
        "Error.Connect",
        "The connection was refused or could not be made.",
    ),
    ("Error.Dns", "The name of the host did not resolve."),
    ("Error.Tls", "The secure connection could not be made."),
    ("Error.InvalidUrl", "The URL does not parse."),
    (
        "Error.TooLarge",
        "The body of the response is over the limit of 64 MiB.",
    ),
    ("Error.Closed", "A `Body` used after `close()`."),
    (
        "Error.LineTooLong",
        "`Body.read_line` found no end of line in the first mebibyte (`set_line_limit` changes that), or `read_until` found no delimiter within its limit.",
    ),
    (
        "Error.InvalidData",
        "`Body.read_line` got a line that is not UTF-8 text. The line is gone from the body; read binary data with `read`.",
    ),
    (
        "Error.UnexpectedEnd",
        "`Body.read_exact` met the end of the body before it had `n` bytes, or the connection ended before the body did (a body cut short: what arrived is read first).",
    ),
    (
        "Error.Other",
        "Anything else, such as a bad method or header.",
    ),
    (
        "Response",
        "What a request got back, with the body as text.",
    ),
    ("Response.status", "The status code, such as `200`."),
    (
        "Response.headers",
        "The headers, with lower-case names. A header sent several times is joined with `, `, except `set-cookie`, whose values are joined with a newline.",
    ),
    (
        "Response.body",
        "The body as text. Bytes that are not valid UTF-8 are replaced by U+FFFD; use `get_bytes` for a body that is not text.",
    ),
    (
        "BytesResponse",
        "What a request got back, with the body as it arrived.",
    ),
    ("BytesResponse.status", "The status code, such as `200`."),
    ("BytesResponse.headers", "The headers, as in `Response`."),
    ("BytesResponse.body", "The body, byte for byte."),
    (
        "StreamResponse",
        "What `get_stream` and `request_stream` give back as soon as the head of the answer is in: the status and headers, and the body to read while it arrives.",
    ),
    ("StreamResponse.status", "The status code, such as `200`."),
    ("StreamResponse.headers", "The headers, as in `Response`."),
    (
        "StreamResponse.body",
        "The body, from which to read while the server is still sending (Server-Sent Events, a streamed model answer, a long poll).",
    ),
    (
        "Body",
        "The body of a streamed response. A read waits without blocking the other coroutines: the coroutine suspends until the line or the bytes are there, and a coroutine cancelled while it waits has taken nothing. Chunked transfer coding is decoded and a `content-length` respected, so a read sees the data and never the framing. The body is read from the connection by a thread of its own into a buffer of 256 KiB, so a server that sends faster than the script reads is held back by the operating system; a read that needs more at once (a longer line, a bigger `read_exact`) lets the buffer grow to what it needs. The timeout of `set_timeout` covers connecting and the head, never the body: a body may go on as long as the server likes. When several coroutines read one body, which of them gets the next line is not specified. Every stream has an agent and connection of its own: a `Body` that is closed or dropped shuts the connection down at once, also while the server is silent. A coroutine that waits in a read of a body keeps the program alive after `main` returns, as one that waits on a `net.Conn` does: `close()` the body or cancel the coroutine to end it. Reads have no time limit unless `set_timeout` sets one.",
    ),
    (
        "Body.read_line",
        "The next line without its `\\n` or `\\r\\n`, or `none` at the end of the body. A last line with no end of line is a line. `Error.LineTooLong` when a line passes the limit and `Error.InvalidData` for one that is not UTF-8 (the line is dropped). If the connection fails before the end of the body, what arrived is read first and then the read fails: `Error.UnexpectedEnd` when the body was cut short, `Error.Timeout` or `Error.Tls` for those causes, and `Error.Connect` for a connection that was reset.",
    ),
    (
        "Body.read",
        "Up to `n` bytes, as soon as at least one has arrived (the pieces are not those of the chunked coding); empty bytes at the end of the body, as `net.Conn.read`.",
    ),
    (
        "Body.read_exact",
        "Exactly `n` bytes, or `Error.UnexpectedEnd` when the body ends first (what arrived stays readable with `read`).",
    ),
    (
        "Body.read_until",
        "The bytes before the next `delim`, which is taken off the body with them; `none` at the end of the body with nothing pending; `Error.LineTooLong` when `max` bytes pass without it. For events that end with a blank line: `read_until(\"\\n\\n\".to_bytes(), 65536)`.",
    ),
    (
        "Body.set_line_limit",
        "The most bytes `read_line` takes before its end of line (1 MiB at first), read at each look of a call.",
    ),
    (
        "Body.set_timeout",
        "Seconds each later read may take altogether, counted from the call; `0` for no limit (the start). A read that runs out ends with `Error.Timeout` and takes nothing: the body stays usable. Like `net.Conn.set_timeout`.",
    ),
    (
        "Body.close",
        "Gives up the rest of the body: what is unread is dropped, reads that wait end with `Error.Closed`, and the connection is shut down at once, even if the server is silent. Never waits; closing twice is fine.",
    ),
    (
        "get",
        "Gets the URL. Redirects are followed, up to 10. The proxy settings of the process (`HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY`) are used; a request to `localhost`, `127.0.0.1` or `::1` never goes through a proxy, so it can reach the machine itself only: a redirect from it to another host is an error (`Error.Other`) and not followed. Waits without blocking other coroutines.",
    ),
    ("post", "Posts `body` to the URL."),
    (
        "post_as",
        "Posts `body` to the URL with the `Content-Type` header set to `content_type`.",
    ),
    (
        "request",
        "Sends a request with any method, headers and body, for example `http.request(\"PUT\", url, {\"Authorization\": token}, body)`.",
    ),
    ("get_bytes", "Gets the URL, with the body as `Bytes`."),
    (
        "get_stream",
        "Gets the URL and returns when the status and headers are in, with a `StreamResponse` whose `body` is read while it arrives: `let r = http.get_stream(url)?` and then `r.body.read_line()?` for each line of a Server-Sent Events stream. Redirects, the proxy and the loopback rules are those of `get`. Waits without blocking other coroutines. The timeout covers the head and not the body.",
    ),
    (
        "request_stream",
        "Like `request`, with the answer streamed as in `get_stream`.",
    ),
    (
        "request_bytes",
        "Like `request`, with the body sent and received as `Bytes`.",
    ),
    (
        "to_text",
        "The same response with its body as text, replacing bytes that are not UTF-8.",
    ),
    (
        "Options",
        "Per-request options for `Client.request` and `Client.request_stream`. Get an empty one from `options` and set the fields you need.",
    ),
    (
        "Options.headers",
        "Headers to send with this request; entries here override default headers of the `Client` with the same name (case-insensitively).",
    ),
    (
        "Options.body",
        "The request body as text (empty sends no body).",
    ),
    (
        "Options.timeout",
        "Optional timeout in seconds for this request alone (`none` uses the client's timeout; `0.0` means no timeout).",
    ),
    (
        "Client",
        "A reusable HTTP client with a connection pool of its own, optional base URL, default headers, and request limits. Create one with `client`. Methods wait without blocking other coroutines.",
    ),
    (
        "Client.set_base_url",
        "Sets the base URL joined onto relative paths passed to `get`, `post`, `request`, `get_stream` and `request_stream` (an empty string clears it). Full `http://` or `https://` URLs are used as given.",
    ),
    (
        "Client.set_header",
        "Sets a default header sent with every request on this client (case-insensitively replacing any earlier default header with the same name). Per-request headers override it.",
    ),
    (
        "Client.remove_header",
        "Removes a default header by name (case-insensitively). Does nothing if absent.",
    ),
    (
        "Client.set_timeout",
        "Sets the default timeout in seconds for requests on this client (30 seconds at first; `0` means no timeout). For `get_stream` and `request_stream` it covers connecting and the head only.",
    ),
    (
        "Client.set_max_redirects",
        "Sets the maximum number of redirects followed per request (10 at first; `0` disables following redirects and returns the redirect response as data).",
    ),
    (
        "Client.set_max_bytes",
        "Sets the maximum response body size in bytes for buffered requests (`get`, `post`, `request`; 64 MiB at first). Larger bodies fail with `Error.TooLarge`.",
    ),
    (
        "Client.set_allow_loopback",
        "Controls whether requests (and redirects or DNS resolutions) may target loopback addresses (`localhost`, `127.0.0.0/8`, `::1`) and the unspecified address (`0.0.0.0`, `::`, and the legacy IPv4 spellings of them); `true` by default. With `false` a request to one of those is refused, also after a redirect and when a proxy is set. This is not protection against server-side request forgery (SSRF): it does not block private ranges (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `fc00::/7`) or link-local addresses such as the cloud metadata address `169.254.169.254`. A program that fetches URLs chosen by someone else must check the address itself, or run where the network does not reach such hosts.",
    ),
    (
        "Client.set_roots",
        "Trusts only the certificates in `pem` (text with one or more `-----BEGIN CERTIFICATE-----` blocks) for `https` requests of this client, in place of the built-in list of public authorities: for a server whose certificate comes from a private authority. Text that is only whitespace gives the built-in list back. Text that is not a certificate is `Error.Tls`, and changes nothing. The calls of the module (`http.get` and the rest) always use the built-in list.",
    ),
    (
        "Client.get",
        "Gets `path_or_url` (joined onto `base_url` if relative) using the client's default headers, timeout and limits.",
    ),
    (
        "Client.post",
        "Posts `body` to `path_or_url`, adding `Content-Type: text/plain; charset=utf-8` unless the client already has a default `Content-Type` header.",
    ),
    (
        "Client.request",
        "Sends a request with `method`, `path_or_url`, and per-request `Options` (headers merged on top of defaults, body, and optional timeout override).",
    ),
    (
        "Client.get_stream",
        "Gets `path_or_url` and returns a `StreamResponse` as soon as the status and headers arrive.",
    ),
    (
        "Client.request_stream",
        "Like `request`, returning a `StreamResponse` as soon as the head arrives.",
    ),
    (
        "client",
        "Creates a new `Client` with its own connection pool and default settings.",
    ),
    (
        "options",
        "Empty `Options`: no headers, empty body, no timeout override.",
    ),
    (
        "set_timeout",
        "Sets the time one whole request may take, from connecting to the last byte, for the rest of the program. The default is 30 seconds, and `0` means no timeout. For `get_stream` and `request_stream` it covers connecting and the head of the answer, and never the body.",
    ),
];

const ARGS: Table = &[
    ("Error", "Why `check` or `Parser` refused the arguments."),
    (
        "Error.UnknownOption",
        "An option that the program does not know (from `check`).",
    ),
    (
        "Error.UnknownFlag",
        "A flag or option that the parser does not recognize.",
    ),
    (
        "Error.MissingValue",
        "An option that takes a value was given without one.",
    ),
    (
        "Error.MissingRequired",
        "A required option was not provided.",
    ),
    (
        "Error.InvalidInt",
        "An integer option's value could not be parsed as an integer.",
    ),
    (
        "Error.InvalidFloat",
        "A float option's value could not be parsed as a number.",
    ),
    (
        "Error.TooManyArgs",
        "Too many positional arguments were provided.",
    ),
    ("Error.Other", "Any other argument parsing failure."),
    (
        "Parsed",
        "The parsed command-line arguments returned by `Parser.parse` and `Parser.parse_args`.",
    ),
    ("Parsed.flag", "Whether the boolean flag `name` was set."),
    (
        "Parsed.option",
        "The string value of option `name` (or its non-empty default), or `none` if omitted.",
    ),
    (
        "Parsed.int_option",
        "The integer value of option `name` (or its non-zero default), or `none` if omitted.",
    ),
    (
        "Parsed.positionals",
        "The positional arguments in order, including everything after `--`.",
    ),
    (
        "Parsed.help_requested",
        "Whether `-h` or `--help` was given.",
    ),
    (
        "Parser",
        "A declarative command-line argument parser, created with `parser`. Configure flags, options and positionals, then call `parse` or `parse_args`.",
    ),
    (
        "Parser.flag",
        "Declares a boolean flag (`--name`, and optionally `-short`).",
    ),
    (
        "Parser.option",
        "Declares an optional string option (`--name VAL`, `--name=VAL`, and optionally `-short VAL`), with an optional non-empty `default`.",
    ),
    (
        "Parser.required_option",
        "Declares a required string option (`--name VAL`, `--name=VAL`, and optionally `-short VAL`). Missing it is `Error.MissingRequired` unless help is requested.",
    ),
    (
        "Parser.int_option",
        "Declares an integer option (`--name N`, `--name=N`, and optionally `-short N`), with an optional non-zero `default`. Non-integer values fail with `Error.InvalidInt`.",
    ),
    (
        "Parser.positional",
        "Declares a named positional argument for `help_text` formatting.",
    ),
    (
        "Parser.help_text",
        "Generates formatted `Usage: ...`, `Arguments:` and `Options:` help text, automatically including `-h, --help`.",
    ),
    (
        "Parser.parse",
        "Parses an explicit argument list (`argv`), handling `--flag`, `-f`, combined boolean short flags like `-vf`, `--opt val`, `--opt=val`, `-o val`, `--`, and `-h`/`--help`.",
    ),
    (
        "Parser.parse_args",
        "Parses the program's own arguments (the same list `args.list()` returns).",
    ),
    (
        "check",
        "Checks the arguments of the program against the options it knows: `flags` take no value and `values` take one. Gives `Error.UnknownOption` for the first option that is in neither list, naming it and, when one is close, the known option it may be a typo of: the message of `--staus` is \"unknown option `--staus` (did you mean `--status`?)\". Words after `--` are not looked at, and the word after an option of `values` is its value. Call it first in `main`: `args.check([\"quiet\", \"q\"], [\"status\"])?`.",
    ),
    (
        "list",
        "The arguments of the program as they were given, nothing removed.",
    ),
    (
        "flag",
        "Whether the option is given: `flag(\"verbose\")` is true for `--verbose`, and `flag(\"v\")` for `-v` or `-qv`.",
    ),
    (
        "value",
        "The value of an option, from `--name=value`, `--name value`, `-n value` or `-n=value`, or `none`. When it is given several times the last wins.",
    ),
    (
        "positional",
        "The arguments that are not options and not the values of options. Everything after `--` is positional. Only the form `--name=value` is known to take a value here; see `positional_with`.",
    ),
    (
        "positional_with",
        "Like `positional`, with the options that take the next word as their value when it is written after a space (`--out file`) listed in `value_options`.",
    ),
    (
        "parser",
        "Creates a new declarative `Parser` with program `name` and optional `about` description.",
    ),
];

const PROCESS: Table = &[
    (
        "Error",
        "Why a program could not be run. A program that runs and exits with a status other than 0 is an `Output`, except for `output`, which turns that into `Failed`.",
    ),
    ("Error.NotFound", "There is no such program."),
    ("Error.PermissionDenied", "The program may not be run."),
    (
        "Error.Failed",
        "`output` ran a program that ended with a status other than 0.",
    ),
    (
        "Error.Cancelled",
        "The program was stopped because the coroutine waiting for it was cancelled. Only the program itself is ended, and with `Options.group` its process group too.",
    ),
    (
        "Error.InvalidDirectory",
        "The working folder (`options.cwd`) is missing or is not a folder.",
    ),
    (
        "Error.InvalidOptions",
        "Options that do not go together: `piped` and `input` both ask for the program's standard input, and `terminal` does not go with `piped`, `input` or `group` (or with `spawn_with`).",
    ),
    (
        "Error.NotPiped",
        "`stdin`, `stdout` or `stderr` of a `Child` that was not started with `Options.piped`.",
    ),
    (
        "Error.Closed",
        "A `Stdin` or `Stream` used after it was closed here, or (`Stdin`) after the program was killed, collected with `join` or `try_wait`, or its `Child` was dropped.",
    ),
    (
        "Error.BrokenPipe",
        "Writing to a program that does not read its input any more: it ended, or closed its standard input.",
    ),
    (
        "Error.LineTooLong",
        "`read_line` found no end of line in the first mebibyte (`set_line_limit` changes that), or `read_until` found no delimiter within its limit.",
    ),
    (
        "Error.InvalidData",
        "`read_line` got a line that is not UTF-8 text. The line is gone from the stream; read binary output with `read`.",
    ),
    (
        "Error.UnexpectedEnd",
        "`read_exact` met the end of the stream before it had `n` bytes.",
    ),
    (
        "Error.Timeout",
        "A read of a `Stream` took longer than its `set_timeout` (the stream is still usable).",
    ),
    ("Error.Other", "Any other failure."),
    (
        "Child",
        "A running program, from `spawn`. A `Child` that is dropped before the program ended kills it (the program, and with `Options.group` its whole group), and so is one still alive when this program ends. The `_bytes` methods give the same as the others with `BytesOutput`.",
    ),
    ("Child.id", "The number the system gives the process."),
    (
        "Child.try_wait",
        "`none` while the program runs, and while a program it started still holds its output pipes; then its `Output` once it ended. It never waits. Poll it with `wait(0.01)` between calls so that other coroutines run.",
    ),
    (
        "Child.join",
        "Waits until the program ends and its output pipes end, and gives its `Output`. Only the coroutine that calls it waits: the others run meanwhile, and one of them may `kill` the program, which wakes the waiter with what it wrote. Cancelling the waiting coroutine (`cancel()`, or a timeout that stops it) ends the wait and leaves the program running, so the `Child` can be killed, read or joined again; a timeout is a `task.select` on a channel that a coroutine joining the program sends to, and a timer. It closes the input of a program started with `Options.piped` before it waits, and lifts the limit on unread output, as the end of the program does (a cancel does not reopen the input).",
    ),
    (
        "Child.wait",
        "Waits until the program ends and gives its exit status (`-1` when the system gives none, minus the signal number when a signal ended it on Unix). Only the coroutine that calls it waits, and a cancel ends the wait with the program untouched. It takes nothing else: the input stays open, the output pipes are not waited for (a program it started that still holds them does not hold it up) and are not read, and `join`, `try_wait` and `kill` still give the output. Gives the same status every time.",
    ),
    (
        "Child.kill",
        "Ends the program now (fine if it ended already) and gives its `Output` so far. It returns as soon as the program is dead: a program it started in turn that still holds the output pipes (`sh -c 'sleep 30'` where the shell forks) does not hold it up, and what that one writes later is lost (it may be ended by SIGPIPE). With `Options.group` on Unix the whole process group is ended, such programs included; without it only the program itself. Once `try_wait` or `join` has collected the program it does nothing. For a program started with `Options.piped` the `Stdin` is closed, and a `Stream` reads what the program wrote before it died and then `none`.",
    ),
    (
        "Child.stdin",
        "The standard input of a program started with `Options.piped`, as a `Stdin`. Any number of calls give handles to the same pipe. `Error.NotPiped` for a program started without `piped`. `join` closes it before it waits (a program that reads its input to the end would never end otherwise), and so do the end of the program and `kill`.",
    ),
    (
        "Child.stdout",
        "The standard output of a program started with `Options.piped`, as a `Stream` to read while the program runs. From the first call on, the output is the handle's: the `Output` that `try_wait`, `join` and `kill` give has none of it (its `stdout` is empty), and the handle reads it to the end, also after the program was collected. A program whose taken output is not read waits once 1 MiB of it is unread, as on a pipe nobody reads, except while `join` or `kill` waits for it (the program must be able to end); read the stream, or `close` it to throw the output away. An output whose handle was never taken is kept in memory for the `Output`. `Error.NotPiped` for a program started without `piped`.",
    ),
    (
        "Child.stderr",
        "The standard error of a program started with `Options.piped`, as a `Stream`; see `stdout`.",
    ),
    (
        "Child.try_wait_bytes",
        "Like `try_wait`, with the output as `BytesOutput`.",
    ),
    (
        "Child.join_bytes",
        "Like `join`, with the output as `BytesOutput`.",
    ),
    (
        "Child.kill_bytes",
        "Like `kill`, with the output as `BytesOutput`.",
    ),
    (
        "Stdin",
        "The standard input of a program started with `Options.piped`, from `Child.stdin`. Writes never block the other coroutines: a write that finds the pipe full (the program is not reading) suspends its coroutine until the program has taken the data. Writes are made in the order they were called. Cancelling a coroutine that waits in a write does not take the write back: the data is still delivered.",
    ),
    (
        "Stdin.write",
        "Writes all of `text` and returns when the program has taken it. `Error.BrokenPipe` if the program no longer reads, `Error.Closed` after `close`.",
    ),
    ("Stdin.write_bytes", "Like `write`, with bytes."),
    (
        "Stdin.write_line",
        "Writes `text` and a `\\n` as one write, so that lines written by different coroutines never mix.",
    ),
    (
        "Stdin.close",
        "The program reads the end of its input once the writes called before have been taken. Never waits and never fails; closing twice is fine, and a later write is `Error.Closed`.",
    ),
    (
        "Stream",
        "The standard output or error of a program started with `Options.piped`, from `Child.stdout` and `Child.stderr`. Reads wait without blocking the other coroutines: the coroutine suspends until the line or the bytes are there. A read takes bytes off the stream only when it returns, so a coroutine cancelled while it waits has taken nothing. When several coroutines read one stream, which of them gets the next line is not specified. Reads have no time limit unless `set_timeout` sets one. A coroutine that waits in a read keeps the program alive after `main` returns, as one that waits on a `net.Conn` does: `close()` the stream, end the program (`kill`), or cancel the coroutine to end it.",
    ),
    (
        "Stream.read_line",
        "The next line without its `\\n` or `\\r\\n`, or `none` at the end of the stream (the program ended and everything it started that kept the pipe). A last line with no end of line is a line. `Error.LineTooLong` when a line passes the limit and `Error.InvalidData` for one that is not UTF-8 (the line is dropped).",
    ),
    (
        "Stream.read",
        "Up to `n` bytes: waits until at least one is there, and gives empty bytes at the end of the stream.",
    ),
    (
        "Stream.read_exact",
        "Exactly `n` bytes, or `Error.UnexpectedEnd` when the stream ends first (what arrived stays readable with `read`).",
    ),
    (
        "Stream.read_until",
        "The bytes before the next `delim`, which is taken off the stream with them; `none` at the end of the stream with nothing pending; `Error.LineTooLong` when `max` bytes pass without it.",
    ),
    (
        "Stream.set_line_limit",
        "The most bytes `read_line` takes before its end of line (1 MiB at first), read at each look of a call.",
    ),
    (
        "Stream.set_timeout",
        "Seconds each later read may take altogether, counted from the call; `0` for no limit (the start). A read that runs out ends with `Error.Timeout` and takes nothing: the stream stays usable. Like `net.Conn.set_timeout`.",
    ),
    (
        "Stream.close",
        "Gives up reading: what is unread is dropped and what the program writes from now on is read and thrown away, so it is never held up by a reader that is gone. Reads that wait end with `Error.Closed`. Never waits; closing twice is fine.",
    ),
    (
        "Output",
        "What a finished program left behind. Text that is not valid UTF-8 is replaced by U+FFFD; use `run_bytes` (or the `_bytes` methods of `Child`) to get the bytes. The output a call collects, standard output and standard error together, is limited to 64 MiB (less under a memory limit of the host): a program that writes more makes the call fail with `Error.Other` and the message \"`NAME` wrote more than 64 MiB of output\", where NAME is the program (the message gives the limit in bytes when a memory limit lowered it). The limit does not apply to a `Stream` of a program started with `Options.piped`, which reads the output as it comes.",
    ),
    (
        "Output.status",
        "The exit code. A program ended by a signal has `-N` for signal N on Unix, and `-1` when the system says no more.",
    ),
    (
        "Output.stdout",
        "What the program wrote to its standard output.",
    ),
    (
        "Output.stderr",
        "What the program wrote to its standard error.",
    ),
    (
        "BytesOutput",
        "What a finished program left behind, as the bytes it wrote: nothing is replaced, so output that is not UTF-8 (a compressed stream, a picture) arrives as it was written. From `run_bytes` and `run_bytes_with`, and the `_bytes` methods of `Child`.",
    ),
    (
        "BytesOutput.status",
        "The exit code, as in `Output.status`.",
    ),
    (
        "BytesOutput.stdout",
        "What the program wrote to its standard output.",
    ),
    (
        "BytesOutput.stderr",
        "What the program wrote to its standard error.",
    ),
    (
        "Options",
        "How to start a program beyond its name and arguments. Get an empty one from `options` and set the fields you need.",
    ),
    (
        "Options.cwd",
        "The folder to run in. The default is the current folder of this program.",
    ),
    (
        "Options.env",
        "Variables to set for the program, on top of the environment of this program.",
    ),
    (
        "Options.input",
        "Text to give the program on its standard input, which is closed after it.",
    ),
    (
        "Options.group",
        "Start the program in a session and process group of its own (Unix), so that `Child.kill`, dropping the `Child` and cancelling the coroutine that waits in `run` end it together with everything it started, `sh -c 'a; b &'` included, also a background job that outlives the program itself while it holds the output pipes. The default is `false`: the program stays in the group and session of this one, so Ctrl-C at the terminal reaches it, and only the program itself is ended. A `group` program does not get the terminal's Ctrl-C and has no controlling terminal (as with Python's `start_new_session`): one that opens `/dev/tty` fails instead of hanging. Under `colibri run` (a program that embeds the language keeps its signals and ends the children itself), when SIGINT or SIGTERM ends this program, the groups of its live `group` children are killed first (the program may also ask for the signal with `os.interrupted` and end them itself). Programs that leave the group on their own (a daemon that calls `setsid`), and members left over once the pipes were closed and the program was collected, are out of reach. On Windows this has no effect yet and only the program itself is ended. `Options` gained this field: build one with `options()`, a literal `Options { ... }` must name `group` too.",
    ),
    (
        "Options.terminal",
        "Give the program this program's own terminal (Unix: its standard input, output and error are ours, it is in the foreground, and Ctrl-C and Ctrl-\\ reach it and not this program, which waits): for an editor or a pager. The terminal must be in the mode the program expects: call it inside `term.hand_over`, which gives the terminal back for its length. For `run_with` and `run_bytes_with` only (the terminal is the program's while this one waits), and it does not go with `input`, `piped` or `group`. `Options` gained this field: build one with `options()`; a literal `Options { ... }` must name `terminal` too.",
    ),
    (
        "Options.piped",
        "Keep the program's standard input, output and error open as handles, for talking to a program that stays alive (a language server, an MCP server): `Child.stdin()`, `Child.stdout()` and `Child.stderr()`. `spawn_with` only: `run` collects everything anyway. It is an error (`Error.InvalidOptions`) together with `input`. `Options` gained this field: build one with `options()`, a literal `Options { ... }` must name `piped` too.",
    ),
    (
        "options",
        "Empty `Options`: no folder, no extra variables, no input, no group, not piped, not on the terminal.",
    ),
    (
        "run",
        "Runs the program with its arguments and waits for it, collecting its output. Inside a coroutine only that coroutine waits, and cancelling it kills the program (only the program itself, unless `Options.group` is set, see `run_with`). A coroutine that still waits in `run` when `main` returns keeps this program alive until that program ends (a thread task blocked in `run` does not: when the program ends, the task is stopped and the program it waits for is killed). No shell reads the arguments. Text that is not UTF-8 is replaced; `run_bytes` keeps it.",
    ),
    ("run_with", "Like `run`, with `Options`."),
    (
        "run_bytes",
        "Like `run`, with the output as `BytesOutput`: the bytes the program wrote, none replaced.",
    ),
    ("run_bytes_with", "Like `run_bytes`, with `Options`."),
    (
        "output",
        "Runs the program and gives what it wrote to standard output. A status other than 0 is `Error.Failed`, with the status and what the program wrote to standard error in the message.",
    ),
    (
        "status",
        "Runs the program with its output going to the output of this program, and gives its exit code. What it writes does not pass through the program's own output buffer.",
    ),
    (
        "shell",
        "Runs a line with the shell of the system: `sh -c` on Unix and `cmd /D /S /C` on Windows. Pipes, wildcards and quoting are the shell's, so a program for several systems should use `run`.",
    ),
    (
        "spawn",
        "Starts the program and returns at once with a `Child`.",
    ),
    ("spawn_with", "Like `spawn`, with `Options`."),
];

const NET: Table = &[
    (
        "Error",
        "Why a socket operation failed: what a program branches on.",
    ),
    ("Error.Refused", "Nothing is listening at the address."),
    (
        "Error.Timeout",
        "A read, a write or a connect took longer than the timeout allows. A connection stays usable for reading, and for writing unless the write sent only part of its data.",
    ),
    (
        "Error.Reset",
        "The peer reset the connection, or the network dropped it.",
    ),
    (
        "Error.BrokenPipe",
        "Writing to a connection that cannot take more: its writing end is shut (`close_write`), the peer is gone, or an earlier write stopped part way. Reading still works.",
    ),
    (
        "Error.AddrInUse",
        "`listen` on an address that another socket uses.",
    ),
    (
        "Error.AddrNotAvailable",
        "`listen` on an address that no interface of this machine has.",
    ),
    (
        "Error.Unreachable",
        "The machine or the network cannot be reached.",
    ),
    ("Error.Dns", "The name did not resolve."),
    (
        "Error.InvalidAddress",
        "An address that is not `host:port`.",
    ),
    ("Error.PermissionDenied", "The system does not allow it."),
    ("Error.Closed", "The `Listener` or `Conn` was closed here."),
    (
        "Error.UnexpectedEnd",
        "`read_exact` met the end of the stream before it had the bytes.",
    ),
    (
        "Error.LineTooLong",
        "`read_line` or `read_until` passed its limit without finding the end.",
    ),
    (
        "Error.InvalidData",
        "`read_line` got a line that is not UTF-8 text. The line is gone from the stream.",
    ),
    (
        "Error.Tls",
        "The TLS part failed: the handshake, the server's certificate (unknown CA, wrong name, expired), a certificate or key that cannot be used, or a stream that ended without the peer's TLS close_notify. The message says which and what to do about it.",
    ),
    (
        "Error.Other",
        "Anything else, with the system's own wording.",
    ),
    (
        "Conn",
        "A TCP connection, from `connect` or `Listener.accept` (or `connect_tls` and `listen_tls`, which add TLS); both ends are the same type. Reads and writes wait without blocking other coroutines, and calls of one kind are served in the order they were made. A read that is cancelled has taken nothing: the bytes stay for the next read.",
    ),
    (
        "Conn.read",
        "Up to `n` bytes: waits until at least one has arrived, and gives empty `Bytes` at the end of the stream.",
    ),
    (
        "Conn.read_exact",
        "Exactly `n` bytes, or `Error.UnexpectedEnd` when the stream ends first.",
    ),
    (
        "Conn.read_line",
        "The next line without its `\\n` or `\\r\\n`, or `none` at the end of the stream. A line longer than the limit (1 MiB, or what `set_line_limit` says) is `Error.LineTooLong`.",
    ),
    (
        "Conn.read_until",
        "The bytes before the next `delim`, which is taken off the stream with them; `none` at the end of the stream with nothing pending. More than `max` bytes before the delimiter is `Error.LineTooLong`.",
    ),
    (
        "Conn.write",
        "Sends all of `text`, or fails; a failure may leave part of it sent.",
    ),
    (
        "Conn.write_bytes",
        "Sends all of `data`, or fails; a failure may leave part of it sent.",
    ),
    (
        "Conn.close",
        "Closes both directions and releases the socket. Whatever waits on the connection ends with `Error.Closed`. It never waits and never fails, and closing twice is fine.",
    ),
    (
        "Conn.close_write",
        "Tells the peer that nothing more comes, after the writes made before it were sent. Reading keeps working.",
    ),
    (
        "Conn.start_tls",
        "Starts TLS as the client on a connection that is plain so far (STARTTLS: say the protocol's own greeting first), checking the server's certificate for `server_name` as `config` says, and returns when the handshake is done. Read the whole answer to the command that starts TLS first: bytes that were read from the connection and not taken yet make the call fail (they would be plain text where TLS must begin), and the connection stays plain. A failed handshake ends the connection.",
    ),
    (
        "Conn.accept_tls",
        "Starts TLS as the server on a connection that is plain so far, with the certificate of `config`, and returns when the handshake is done.",
    ),
    (
        "Conn.handshake",
        "Waits until the TLS handshake of this connection is done, or says why it failed. A connection from `connect_tls` has done it already. One from a `listen_tls` listener does it on its first read or write, so that a client that connects and says nothing holds up nothing; call this to do it now, for example to see a bad client before serving it. On a connection that does not run TLS it is an error (`Error.Other`), so that a program that meant to use TLS finds out; `is_tls` tells the two apart.",
    ),
    (
        "Conn.is_tls",
        "Whether the connection runs TLS (the handshake may still be ahead on an accepted connection).",
    ),
    (
        "Conn.set_line_limit",
        "Sets the most bytes `read_line` takes before the end of the line, from 1 byte to 1 GiB.",
    ),
    (
        "Conn.local_addr",
        "This end of the connection, as `host:port`.",
    ),
    (
        "Conn.peer_addr",
        "The other end of the connection, as `host:port`.",
    ),
    (
        "Conn.set_timeout",
        "Sets how long one read or write may wait, in seconds, from when it is called. `0` means no timeout, which is the default.",
    ),
    ("Listener", "A listening TCP socket, from `listen`."),
    (
        "Listener.addr",
        "The address it listens on, as `host:port`. Listening on port `0` picks a free port, and this says which.",
    ),
    (
        "Listener.accept",
        "Waits for the next connection and returns it.",
    ),
    (
        "Listener.close",
        "Stops listening and frees the port. Whatever waits on the listener ends with `Error.Closed`; connections that were never accepted are reset.",
    ),
    (
        "listen",
        "Starts listening on an address written `host:port`, such as `\"127.0.0.1:8080\"` or `\"[::1]:0\"`. Port `0` asks the system for a free port.",
    ),
    (
        "connect",
        "Connects to an address written `host:port`; a host name is looked up first. Waits without blocking other coroutines.",
    ),
    (
        "connect_timeout",
        "Like `connect`, giving up with `Error.Timeout` after `seconds`.",
    ),
    (
        "TlsClient",
        "How a TLS client checks the server: it trusts the same web roots as `http`, plus those added with `add_roots`. From `tls_client`; pass it to `connect_tls` or `Conn.start_tls`. One value can serve many connections.",
    ),
    (
        "TlsClient.add_roots",
        "Also trusts the certificates in `pem` (one or more `CERTIFICATE` blocks, such as a private CA's root), besides the web roots. Fails when the text holds no certificate. Connections already made are not affected.",
    ),
    (
        "TlsClient.set_insecure",
        "DANGEROUS. With `true`, connections made with this client accept any certificate: any name, any CA, expired ones. Anyone on the path can then read and change the traffic. Only for tests and for talking to a machine you control over a network you trust. `false` turns the checks back on.",
    ),
    (
        "TlsServer",
        "The certificate chain and private key a TLS server presents, from `tls_server` or `tls_server_files`; pass it to `listen_tls` or `Conn.accept_tls`. It can be replaced while the server runs with `reload` and `reload_pem`.",
    ),
    (
        "TlsServer.reload",
        "Reads the two files given to `tls_server_files` again. Every handshake from now on presents the new certificate, also that of a connection accepted before but not yet past its handshake; a connection past its handshake goes on with the old one. A file that is missing or does not parse, or a key that does not match the certificate, is an error and the old certificate stays in use. A server made from text has no files and fails; use `reload_pem`. The files are read with the access `tls_server_files` was called with.",
    ),
    (
        "TlsServer.reload_pem",
        "The same with PEM text: the new certificate chain and key, checked before they replace the old ones.",
    ),
    (
        "tls_client",
        "Settings for connecting with TLS: the web roots that `http` trusts and nothing else. Add a private CA with `add_roots`.",
    ),
    (
        "tls_server",
        "A server certificate from PEM text: the chain (the server's certificate first, then any intermediates) and the private key (PKCS#8, PKCS#1 or SEC1). Fails when they do not parse or the key does not match the certificate.",
    ),
    (
        "tls_server_files",
        "Like `tls_server`, reading the certificate chain and key from files (of 1 MiB at most); `TlsServer.reload` reads them again.",
    ),
    (
        "connect_tls",
        "Connects to `host:port` and does the TLS handshake as the client, checking that the certificate is valid for `host` (a name or an IP address) as `config` says. Waits without blocking other coroutines; the handshake has no time limit of its own, so use `connect_timeout` and `Conn.start_tls` with `Conn.set_timeout` where one is needed. A handshake that fails closes the connection and is `Error.Tls`.",
    ),
    (
        "listen_tls",
        "Like `listen`, with TLS on every accepted connection, using the certificate of `config`. The handshake happens on the connection's first read or write (or `Conn.handshake`), not in `accept`.",
    ),
];

const WEBSOCKET: Table = &[
    (
        "Error",
        "Why a WebSocket call failed, apart from the connection itself: a connect that is refused, a timeout, a reset, a stream that ended, a TLS failure are `net.Error`, as they are for a `net.Conn`.",
    ),
    (
        "Error.Handshake",
        "The opening handshake failed: the URL is not a `ws` or `wss` URL, the server did not answer `101 Switching Protocols` or answered wrongly (a status, a missing or wrong `Sec-WebSocket-Accept`, an extension or a subprotocol that was not offered), or the request that `accept` read was not a WebSocket upgrade.",
    ),
    (
        "Error.Protocol",
        "The peer broke the protocol: a reserved bit or opcode, a control frame that is long or fragmented, a length that is not in its shortest form, a frame masked the wrong way (a client's must be masked and a server's must not), a continuation with no message begun, a new message inside one, a close frame with a code that cannot be sent. The close frame with code 1002 was sent (within the close timeout: the message says when the peer did not take it) and the connection is finished.",
    ),
    (
        "Error.TooBig",
        "A frame or a message went over the limit (`set_max_frame`, `set_max_message`). A frame that is over is refused as soon as its header says so, before its payload is waited for. The close frame with code 1009 was sent (within the close timeout: the message says when the peer did not take it) and the connection is finished.",
    ),
    (
        "Error.InvalidUtf8",
        "A text message, or the reason of a close frame, was not UTF-8, detected at the first bad byte. The close frame with code 1007 was sent (within the close timeout: the message says when the peer did not take it) and the connection is finished.",
    ),
    (
        "Error.Closed",
        "The connection is closed: the close handshake is over, this end has sent its close frame (so no message can follow it), or a failure ended the connection.",
    ),
    (
        "Message",
        "A message that `receive` gives, whole: fragments are put together before it is returned.",
    ),
    ("Message.Text", "A text message (UTF-8, checked)."),
    ("Message.Binary", "A binary message."),
    (
        "Options",
        "The settings of a WebSocket connection, from `options`: pass them to `connect_with`, `accept` or `httpd.websocket`. The defaults are what `connect` uses: no extra headers or subprotocols, the web roots for `wss`, frames and messages of at most 16 MiB, 30 seconds for the opening handshake (each step: the connect with its TLS handshake, the request, the answer) and 5 seconds for the closing one. One value can serve many connections; changing it does not change a socket made before.",
    ),
    (
        "Options.add_header",
        "Adds a header to the handshake request of a client (`Authorization`, `Cookie`, `Origin`, `User-Agent`). The ones the handshake sets itself (`Host`, `Upgrade`, `Connection`, `Sec-WebSocket-*`) are refused, and so is a value with a line break. A mistake is a panic.",
    ),
    (
        "Options.add_subprotocol",
        "A client offers it (the offers go in the order they were added: first is preferred); a server supports it, and chooses the first one the client offered that it supports (none: no subprotocol, and the client decides whether that is acceptable). `Socket.subprotocol` says which was chosen.",
    ),
    (
        "Options.set_tls",
        "The trust settings for `wss` (a `net.TlsClient`: extra roots with `add_roots`, or `set_insecure`). By default a `wss` connection trusts what `net.tls_client()` trusts and checks the certificate for the host of the URL.",
    ),
    (
        "Options.set_max_message",
        "The most bytes one message may add up to, over all its frames (1 to 2^31; the start is 16 MiB). A message that goes over is `Error.TooBig`, close code 1009. A connection holds up to this much for the message being received, charged to the program's memory limit, so a server with many connections sets it to what its messages need.",
    ),
    (
        "Options.set_max_frame",
        "The most bytes one frame may carry (1 to 2^31; the start is 16 MiB). A frame that announces more is `Error.TooBig` at its header. A peer cannot make the connection hold more than this for a frame it has not finished.",
    ),
    (
        "Options.set_handshake_timeout",
        "Seconds each step of the opening handshake may take (the connect, the TLS handshake, writing the request, reading the answer or the request); `0` for no limit; the start is 30. A step that runs out is `net.Error.Timeout`.",
    ),
    (
        "Options.set_close_timeout",
        "Seconds a close may take: `Socket.close` sending its close frame and waiting for the peer's, and the close frame a socket sends when it answers the peer's or when the peer broke the rules. `0` for no limit; the start is 5. The connection is closed when it runs out, so a peer that reads nothing cannot hold a close.",
    ),
    (
        "Socket",
        "A WebSocket connection, from `connect`, `accept` or (in `httpd`) the handler of `httpd.websocket`; the two ends are the same type. It is a `net.Conn` underneath, so it costs no thread, every wait is the connection's own, a cancelled call has taken nothing, and calls of one kind are served in the order they were made. `receive` and the sends can run in different coroutines; a send is one write of one whole frame, so messages of different coroutines never interleave. A receive that stops part way through a message (a timeout, a cancel) keeps what it has for the next one. A peer cannot get past the limits: see `Error`.",
    ),
    (
        "Socket.receive",
        "The next message, whole. `none` when the peer closed the connection with a close frame, which has been answered (`close_code` and `close_reason` say what it carried), and again on every later call. Pings are answered here (one pong each, before the next frame is read) and are not messages, and pongs are dropped. Other ends of the stream are errors: a stream that ends without a close frame is `net.Error.UnexpectedEnd`. Waits without blocking other coroutines, and the timeout of `set_timeout` covers the whole call, pings included.",
    ),
    (
        "Socket.send_text",
        "Sends a text message in one frame. `Error.Closed` after this end has sent its close frame.",
    ),
    ("Socket.send_bytes", "Sends a binary message in one frame."),
    (
        "Socket.ping",
        "Sends a ping with up to 125 bytes of `data`. The peer's pong is read and dropped by `receive`, which does not return for it (and whose `set_timeout` it does not extend), so a pong does not show the script that the peer is alive: a program that needs to know sends messages of its own that the peer answers, and reads with a `set_timeout`.",
    ),
    (
        "Socket.close",
        "The closing handshake from this end: sends a close frame with `code` (1000 for a normal close, 1001 to 1003 and 1007 to 1014 as RFC 6455 defines them, 3000 to 4999 for your own) and a `reason` of at most 123 bytes, then reads and drops what the peer still sends until its close frame arrives, and closes the connection. All of it takes at most the close timeout of the `Options`: a close frame that cannot be sent in that time (a peer that reads nothing) is `net.Error.Timeout`, and the connection is closed all the same. Does nothing when the connection is closed already. If another coroutine is in `receive`, it gets the peer's close frame and returns `none`. A code or reason that cannot be sent is a panic.",
    ),
    (
        "Socket.abort",
        "Closes the connection at once, with no close frame, and never waits. Whatever waits on the socket ends with `net.Error.Closed`.",
    ),
    (
        "Socket.set_timeout",
        "Seconds each later `receive` or send may take altogether, counted from the call; `0` for no limit (the start). A call that runs out ends with `net.Error.Timeout`; the socket stays usable, and a receive that stopped inside a message keeps what it had. Like `net.Conn.set_timeout`.",
    ),
    (
        "Socket.set_max_message",
        "Changes the message limit for the frames that are read from now on (see `Options.set_max_message`).",
    ),
    (
        "Socket.set_max_frame",
        "Changes the frame limit for the frames that are read from now on (see `Options.set_max_frame`).",
    ),
    (
        "Socket.subprotocol",
        "The subprotocol the handshake agreed on; \"\" when there is none.",
    ),
    (
        "Socket.close_code",
        "The code of the close frame the peer sent (1005 when it carried none), or `none` while none has arrived.",
    ),
    (
        "Socket.close_reason",
        "The reason of the close frame the peer sent; \"\" when there was none.",
    ),
    (
        "Socket.is_open",
        "Whether messages can still be sent: no close frame has been sent or received, and nothing failed.",
    ),
    (
        "Socket.path",
        "The request target of the handshake (`/chat?room=7`), for a socket made by `accept`; \"\" for the others.",
    ),
    (
        "Socket.header",
        "A header of the handshake request, for a socket made by `accept` (the name without regard to case; repeated fields are joined with `, `); `none` for the others or when the header is not there. (A server made with `httpd` reads them from its `Request`.)",
    ),
    ("Socket.peer_addr", "The peer's `host:port`."),
    ("Socket.local_addr", "This end's `host:port`."),
    (
        "options",
        "A new `Options` with the defaults. Needs no capability: it only holds settings.",
    ),
    (
        "connect",
        "Connects to a `ws://host[:port]/path` or `wss://...` URL (the ports are 80 and 443), makes the opening handshake and gives the socket. `wss` runs TLS as `net.connect_tls` does, checking the certificate for the host of the URL, and with the default settings the same roots as `http`. Redirects are not followed, and a URL with user information is refused (send credentials in a header). The handshake checks `Sec-WebSocket-Accept`; no extension is offered, so there is no permessage-deflate. Waits without blocking other coroutines, under the 30 seconds of `Options.set_handshake_timeout`. Needs the `net` capability, like `net.connect`.",
    ),
    (
        "connect_with",
        "`connect` with the `Options`: extra headers, subprotocols, TLS settings for `wss`, limits and timeouts.",
    ),
    (
        "accept",
        "Serves the opening handshake on a connection from `net.Listener.accept` (or `net.listen_tls`, which makes `wss`) that nothing has read: reads the request, answers `101 Switching Protocols` (or an error status: 400, or 426 for a version other than 13), and gives the socket, which is the server's end (it sends unmasked frames and refuses unmasked ones from the client). The subprotocols of the `Options` are the ones it supports. A server that wants `httpd`'s routing, its limits and its https uses `httpd.websocket` instead. The check of the `Origin` of a browser is up to the caller: read it with `Socket.header` (a page of another site can open a WebSocket to your server with the visitor's cookies).",
    ),
    (
        "negotiate",
        "For a server that has read the request itself (`httpd` does): checks the header fields of a request to upgrade (`Upgrade`, `Connection`, `Sec-WebSocket-Key`, `Sec-WebSocket-Version`, and the `Sec-WebSocket-Protocol` the client offered, \"\" for a field that is not there) and gives the value of `Sec-WebSocket-Accept` and the subprotocol that is chosen (\"\" for none). `Error.Handshake` says what is wrong with the request.",
    ),
    (
        "adopt",
        "For a server that has answered the handshake itself (`httpd` does): makes the socket, the server's end, of a connection that has been switched, with the subprotocol that was chosen.",
    ),
];

const DATETIME: Table = &[
    ("MINUTE", "The number of seconds in a minute."),
    ("HOUR", "The number of seconds in an hour."),
    ("DAY", "The number of seconds in a day."),
    ("WEEK", "The number of seconds in a week."),
    ("Error", "Why a date could not be made or read."),
    (
        "Error.OutOfRange",
        "A field is outside its range: month 13, 30 February, hour 24.",
    ),
    (
        "Error.Syntax",
        "The text does not have the form the pattern, or ISO 8601, says.",
    ),
    (
        "Error.InvalidPattern",
        "The pattern itself is wrong: an unknown specifier, or `%H` together with `%I`.",
    ),
    (
        "DateTime",
        "A date and time of day in the proleptic Gregorian calendar, with an offset from UTC. It is a plain struct, so it compares and prints like one; compare two moments with `to_unix`, since the same moment can be written with different offsets. There are no leap seconds.",
    ),
    ("DateTime.year", "The year, such as `2026`."),
    ("DateTime.month", "The month, 1 to 12."),
    ("DateTime.day", "The day of the month, from 1."),
    ("DateTime.hour", "The hour, 0 to 23."),
    ("DateTime.minute", "The minute, 0 to 59."),
    ("DateTime.second", "The second, 0 to 59."),
    (
        "DateTime.nanosecond",
        "The part of a second, in nanoseconds.",
    ),
    (
        "DateTime.offset",
        "The seconds east of UTC the other fields are written in: `3600` for UTC+1, `0` for UTC.",
    ),
    (
        "DateTime.to_iso",
        "The time as ISO 8601, `2026-01-02T03:04:05Z` or with an offset such as `+02:00`, and with a fraction of a second when there is one.",
    ),
    (
        "DateTime.format",
        "Writes the time as the pattern says, with the specifiers of `datetime.format`. An unknown specifier is a panic.",
    ),
    (
        "DateTime.to_unix",
        "Seconds since 1 January 1970 UTC, with the fraction.",
    ),
    ("DateTime.to_utc", "The same moment written in UTC."),
    (
        "DateTime.to_local",
        "The same moment written with the offset of the local time zone.",
    ),
    (
        "DateTime.with_offset",
        "The same moment written with an offset of `seconds` east of UTC. The offset must be less than a day either way (at most 86399 seconds); a larger one is a panic.",
    ),
    (
        "DateTime.add_seconds",
        "The time `seconds` later (earlier for a negative number), with the same offset.",
    ),
    (
        "DateTime.add_days",
        "The time `days` days (of 86,400 seconds) later (earlier for a negative number), with the same offset.",
    ),
    (
        "DateTime.diff",
        "The seconds from `other` to `self`: positive when `self` is later.",
    ),
    (
        "DateTime.weekday",
        "The day of the week: 1 is Monday and 7 is Sunday.",
    ),
    ("DateTime.day_of_year", "The day of the year, from 1."),
    ("now", "The current time in UTC."),
    (
        "now_local",
        "The current time with the offset of the local time zone.",
    ),
    (
        "new",
        "A time in UTC from its fields, with no fraction of a second. A field outside its range, such as 30 February, is `Error.OutOfRange`.",
    ),
    (
        "from_unix",
        "The time `seconds` after 1 January 1970 UTC, in UTC.",
    ),
    (
        "to_unix",
        "Seconds since 1 January 1970 UTC, with the fraction.",
    ),
    ("to_utc", "The same moment written in UTC."),
    (
        "to_local",
        "The same moment written with the offset of the local time zone.",
    ),
    (
        "with_offset",
        "The same moment written with an offset of `seconds` east of UTC. The offset must be less than a day either way (at most 86399 seconds); a larger one is a panic.",
    ),
    (
        "add",
        "The time `seconds` later (earlier for a negative number), with the same offset.",
    ),
    (
        "diff",
        "The seconds from `b` to `a`: positive when `a` is later.",
    ),
    (
        "weekday",
        "The day of the week: 1 is Monday and 7 is Sunday.",
    ),
    ("day_of_year", "The day of the year, from 1."),
    ("is_leap_year", "Whether the year has 366 days."),
    (
        "days_in_month",
        "The number of days in the month, 1 to 12, of the year.",
    ),
    (
        "format",
        "Writes the time as the pattern says. A specifier is `%` and a letter: `%Y` year, `%y` two-digit year, `%m` month, `%d` day, `%e` day padded with a space, `%-d`, `%-m`, `%-H` and `%-I` the day, month, hour and hour of 12 without padding (`5`, not `05`; `parse` refuses one that is followed by a digit or a numeric specifier, as in `%-d%-m`), `%j` day of the year, `%H` hour, `%I` hour of 12, `%M` minute, `%S` second, `%f` nanoseconds (9 digits), `%L` milliseconds, `%p` AM or PM, `%B` and `%b` month name, `%A` and `%a` day name, `%u` weekday number, `%z` offset as `+0530`, `%:z` as `+05:30`, `%Z` `UTC` or the offset, `%s` Unix seconds, `%F` as `%Y-%m-%d`, `%T` as `%H:%M:%S`, and `%%`. An unknown specifier is a panic.",
    ),
    (
        "parse",
        "Reads a time written as the pattern says, with the specifiers of `format` that can be read (`%-d` reads as `%d`, one or two digits, and must be followed by something that is not a digit, so `%-d%-m` is refused; the names of the days are read and ignored). What the text does not say is `1970-01-01 00:00:00` and an offset of 0, so a pattern with only `%H:%M` gives that time on 1 January 1970 in UTC.",
    ),
    (
        "to_iso",
        "The time as ISO 8601, `2026-01-02T03:04:05Z` or with an offset such as `+02:00`, and with a fraction of a second when there is one.",
    ),
    (
        "parse_iso",
        "Reads an ISO 8601 date and time, `2026-01-02T03:04:05Z`, with an optional fraction and offset.",
    ),
];

const BASE64: Table = &[
    ("Error", "Why a base64 call failed."),
    (
        "Error.Invalid",
        "The text is not base64: a bad character, length or padding.",
    ),
    (
        "encode",
        "The standard base64 text of `data`, with `=` padding.",
    ),
    (
        "decode",
        "The bytes of standard base64 text. White space is not skipped.",
    ),
    (
        "encode_url",
        "The URL-safe base64 text of `data` (`-` and `_`), without padding.",
    ),
    (
        "decode_url",
        "The bytes of URL-safe base64 text without padding.",
    ),
];

const HEX: Table = &[
    ("Error", "Why a hex call failed."),
    (
        "Error.Invalid",
        "The text is not hex: an odd length or a character that is not a digit.",
    ),
    (
        "encode",
        "The lower-case hexadecimal text of `data`, two digits for each byte.",
    ),
    (
        "decode",
        "The bytes of hexadecimal text, in either case. White space is not skipped.",
    ),
];

const HASH: Table = &[
    (
        "Sha256",
        "An incremental SHA-256: feed it pieces with `update` and ask for the digest with `finish`, so a file of any size is hashed with a buffer of one piece. The digest is the one `sha256` gives for all the pieces joined.",
    ),
    ("Sha256.new", "A hasher that has seen no bytes yet."),
    ("Sha256.update", "Adds `data` to what is hashed."),
    (
        "Sha256.finish",
        "The digest of everything added so far, 32 bytes. The hasher is not changed: it can take more bytes, and `finish` again gives the digest of all of them.",
    ),
    (
        "Sha256.finish_hex",
        "The digest as 64 lower-case hexadecimal digits.",
    ),
    ("sha256", "The SHA-256 digest of `data`, 32 bytes."),
    (
        "sha256_hex",
        "The SHA-256 digest of `data` as 64 lower-case hexadecimal digits.",
    ),
    (
        "hmac_sha256",
        "The HMAC-SHA-256 authentication code (RFC 2104) of `data` under `key`, 32 bytes.",
    ),
    (
        "hmac_sha256_hex",
        "The HMAC-SHA-256 authentication code of `data` under `key` as 64 lower-case hexadecimal digits.",
    ),
    (
        "constant_time_eq",
        "Whether `a` and `b` hold the same bytes, comparing every byte without stopping early when their lengths match.",
    ),
];

const CSV: Table = &[
    ("Error", "Why a csv call failed."),
    (
        "Error.Syntax",
        "The text is not valid CSV: an unclosed or misplaced quote.",
    ),
    (
        "Error.Shape",
        "The CSV does not fit what was asked: a record with another number of fields than the header, or a column name that appears twice.",
    ),
    (
        "Error.Separator",
        "The separator is not one character, or is a quote or a line break.",
    ),
    (
        "parse",
        "Reads CSV text (RFC 4180) as a list of records, each a list of fields, using `separator` (`,` by default; one character such as `\";\"` or `\"\\t\"`). Line ends can be CRLF, LF or a lone CR, quoted fields may hold separators, doubled quotes and line breaks, and blank lines are skipped.",
    ),
    (
        "parse_with",
        "Like `parse`, with the separator, one character such as `\";\"` or `\"\\t\"`.",
    ),
    (
        "parse_rows",
        "Reads CSV text whose first record is the header, using `separator` (`,` by default), as one map for each other record from column name to field.",
    ),
    ("parse_rows_with", "Like `parse_rows`, with the separator."),
    (
        "write",
        "Writes the records as CSV text with CRLF after each. A field is quoted only when it has to be.",
    ),
    ("write_with", "Like `write`, with the separator."),
    (
        "write_rows",
        "Writes the header and then the rows, in the order of the header. A key that a row lacks is an empty field, and a key that is not in the header is left out.",
    ),
    ("write_rows_with", "Like `write_rows`, with the separator."),
];

const TOML: Table = &[
    ("Error", "Why a toml call failed."),
    ("Error.Syntax", "The text is not TOML."),
    (
        "Error.Mismatch",
        "The TOML is fine but is not a value of the type asked for.",
    ),
    (
        "Error.Unsupported",
        "The type or value cannot be read from or written to TOML: a class, a function, `null`, a non-finite float, or a non-map root.",
    ),
    (
        "parse",
        "Reads TOML text into a `json.Value`, the same tree type as for JSON, so it is read with `get`, `at` and the `as_` methods.",
    ),
    (
        "decode",
        "Reads TOML text as a value of the type `T`, with the rules of `json.decode`: `toml.decode[Config](text)`.",
    ),
    (
        "decode_strict",
        "Like `decode`, but a key that the type does not have is an `Error.Mismatch` instead of being ignored, as for `json.decode_strict`: `toml.decode_strict[Config](text)`.",
    ),
    (
        "encode",
        "Writes a struct, a `Map[str, V]` or a `json.Value` table as a TOML document, with the rules of `json.encode`: field names or their `@rename`, `@skip` and `@skip_none`, enums, `Option` and `json.Value` work the same, and `toml.decode` reads the text back. The document is a table, so a value of another kind (a number, a string, a list) is an `Error.Unsupported`, as is a `none` inside a list, a `nan` or an infinity, an integer that does not fit 64 bits, a class, and a `Map` whose keys are not `str`. A `none` field of a table is left out (TOML has no null; `decode` reads the missing key as `none`). A date or time read by `parse` is a string, so it is written as a quoted string, not as a TOML date (a document read and written back changes the type of such a value). A `datetime.DateTime` is a struct and becomes a table of its fields (`year`, `month`, ...), which `decode` reads back, not a TOML date.",
    ),
    (
        "pretty",
        "Like `encode`, with the items of a list on lines of their own.",
    ),
];

const ASSETS: Table = &[
    ("Error", "Why an `assets` call failed."),
    (
        "Error.NotFound",
        "There is no such asset: it is not listed in `[build] assets`, or the file is not there.",
    ),
    (
        "Error.Invalid",
        "The path cannot name an asset: it is empty, absolute, or has `.`, `..`, `\\` or `:` in it.",
    ),
    (
        "Error.InvalidData",
        "`read` on an asset that is not UTF-8 text.",
    ),
    ("Error.Other", "The asset could not be read."),
    (
        "read",
        "The content of an asset as text. A path is relative to the package folder and written with `/`. The assets are the files listed under `[build] assets` in `colibri.toml`; a program made by `colibri build` carries them inside.",
    ),
    ("read_bytes", "The content of an asset as `Bytes`."),
    (
        "list",
        "The names directly in a folder of assets, sorted. A name that is a folder ends with `/`; `\"\"` is the package folder.",
    ),
];

const LOG: Table = &[
    ("Error", "Why a log call failed."),
    (
        "Error.InvalidLevel",
        "The level is not `debug`, `info`, `warn` or `error` (or `off`, for the minimum).",
    ),
    (
        "debug",
        "Logs a message at the `debug` level, the lowest, with optional `key=value` `fields` (`none` by default).",
    ),
    (
        "debug_with",
        "Logs at the `debug` level with `key=value` fields after the message.",
    ),
    (
        "info",
        "Logs a message at the `info` level, with optional `key=value` `fields` (`none` by default).",
    ),
    (
        "info_with",
        "Logs at the `info` level with `key=value` fields after the message.",
    ),
    (
        "warn",
        "Logs a message at the `warn` level, with optional `key=value` `fields` (`none` by default).",
    ),
    (
        "warn_with",
        "Logs at the `warn` level with `key=value` fields after the message.",
    ),
    (
        "error",
        "Logs a message at the `error` level, the highest, with optional `key=value` `fields` (`none` by default).",
    ),
    (
        "error_with",
        "Logs at the `error` level with `key=value` fields after the message.",
    ),
    (
        "log",
        "Logs at the level given by name, with optional `key=value` `fields` (`none` by default). An unknown level is `Error.InvalidLevel`.",
    ),
    ("log_with", "Like `log`, with fields."),
    (
        "set_level",
        "Sets the minimum level a message needs to be written: `debug`, `info`, `warn`, `error` or `off`. It is `info` unless `COLIBRI_LOG` says otherwise, and a call wins over the variable.",
    ),
    ("level", "The minimum level, by name."),
    (
        "enabled",
        "Whether a message at that level would be written, for skipping work that only builds the message. A name that is not a level is a panic.",
    ),
    (
        "set_timestamps",
        "Turns the time (UTC, such as `2026-01-02T03:04:05.678Z`) before each line on or off.",
    ),
];

const URL: Table = &[
    ("Error", "Why a url call failed."),
    (
        "Error.Syntax",
        "The text is not a URL, or a `Url` cannot be written as one.",
    ),
    (
        "Error.Escape",
        "A bad `%` escape, or escaped bytes that are not UTF-8 text.",
    ),
    (
        "Error.NotAbsolute",
        "The base of a `join` is not an absolute URL.",
    ),
    (
        "Url",
        "A URL taken apart. Every part is as written, still percent-encoded; `decode` reads one.",
    ),
    ("Url.scheme", "The scheme in lower case, such as `https`."),
    ("Url.user", "The user name, or `none`."),
    ("Url.password", "The password, or `none`."),
    (
        "Url.host",
        "The host in lower case, without brackets for an IPv6 address. `some(\"\")` for `file:///x` and `none` for `mailto:a@b`.",
    ),
    ("Url.port", "The port number, or `none`."),
    ("Url.path", "The path; it can be empty."),
    ("Url.query", "The query without its `?`, or `none`."),
    ("Url.fragment", "The fragment without its `#`, or `none`."),
    (
        "Url.format",
        "Writes this `Url` back as text. It does not encode: a part that would not read back is `Error.Syntax`, so `url.encode` the parts first.",
    ),
    (
        "Url.query_params",
        "Parses the query into decoded `(key, value)` pairs in order, or an empty list when there is no query.",
    ),
    (
        "Url.query_map",
        "Parses the query into a `Map` (keeping the first value for repeated keys), or an empty `Map` when there is no query.",
    ),
    (
        "Url.query_param",
        "The decoded value of the first query parameter named `name`, or `none` when absent.",
    ),
    (
        "Url.with_path",
        "A copy of this `Url` with `path` replaced.",
    ),
    (
        "Url.with_query",
        "A copy of this `Url` with `query` replaced (pass `none` to clear it).",
    ),
    (
        "Url.with_fragment",
        "A copy of this `Url` with `fragment` replaced (pass `none` to clear it).",
    ),
    (
        "parse",
        "Reads an absolute URL, one with a scheme, following RFC 3986 strictly. A space, a non-ASCII character or a `%` without two hex digits is `Error.Syntax`.",
    ),
    (
        "format",
        "Writes a `Url` back as text. It does not encode: a `Url` made by hand with a part that would not read back (a space or a `?` in the path) is `Error.Syntax`, so `encode` the parts first.",
    ),
    (
        "join",
        "Resolves a reference against an absolute base as RFC 3986 says: `join(\"http://a/b/c/d\", \"../g\")` is `http://a/b/g`.",
    ),
    (
        "encode",
        "Percent-encodes the UTF-8 bytes of `text`, leaving letters, digits and `-._~`.",
    ),
    (
        "encode_path",
        "Like `encode`, but it also leaves `/` and the other characters a path segment may hold.",
    ),
    (
        "encode_form",
        "Like `encode`, with a space written as `+`, for a form.",
    ),
    ("decode", "Reads `%XX` escapes. A `+` stays a `+`."),
    ("decode_form", "Like `decode`, with `+` read as a space."),
    (
        "decode_bytes",
        "Like `decode`, but the result need not be UTF-8 text.",
    ),
    (
        "parse_query",
        "Splits a query (without its `?`) such as `a=1&b=2` into pairs in order, with `+` and `%XX` decoded. A pair with no `=` has the value `\"\"`, and empty pairs are skipped.",
    ),
    (
        "parse_query_map",
        "Like `parse_query`, as a `Map`. For a key that is repeated the first value stays.",
    ),
    (
        "format_query",
        "Writes pairs as a query, encoded as a form.",
    ),
    (
        "format_query_map",
        "Writes a `Map` as a query, encoded as a form.",
    ),
];

const GZIP: Table = &[
    ("Error", "Why a gzip call failed."),
    (
        "Error.Invalid",
        "The data is not gzip, or is damaged or cut short.",
    ),
    (
        "Error.TooLarge",
        "The decompressed data would be longer than the limit.",
    ),
    (
        "Error.Argument",
        "A level outside 0 to 9, or a negative limit.",
    ),
    ("Error.NotFound", "A file to read or write is not there."),
    (
        "Error.PermissionDenied",
        "A file may not be read or written.",
    ),
    ("Error.Other", "Any other failure to read or write a file."),
    (
        "compress",
        "The gzip data of `data`, at `level` (from 0, stored, to 9; 6 by default; an out-of-range level is a panic). The header holds no time and no name, so the same bytes always give the same output.",
    ),
    (
        "compress_level",
        "Like `compress` at a level from 0 (stored, not compressed) to 9, returning `Error.Argument` if out of range.",
    ),
    (
        "decompress",
        "The bytes inside gzip data, or inside several gzip members one after the other. The result may be at most `max_bytes` (256 MiB by default), or the data is `Error.TooLarge`.",
    ),
    (
        "decompress_up_to",
        "Like `decompress`, with the largest result you accept, in bytes.",
    ),
    (
        "compress_file",
        "Compresses the file `from` into the file `to`, which is written only when the work succeeded.",
    ),
    (
        "decompress_file",
        "Decompresses the file `from` into the file `to`, with a limit of `max_bytes` (256 MiB by default).",
    ),
    (
        "decompress_file_up_to",
        "Like `decompress_file`, with the largest result you accept, in bytes.",
    ),
];

const ZIP: Table = &[
    ("Error", "Why a zip call failed."),
    (
        "Error.Invalid",
        "The data is not a zip archive, or is damaged.",
    ),
    (
        "Error.Unsupported",
        "The archive uses something this module does not read or write: encryption, Zip64, several disks, or a method other than stored and deflate.",
    ),
    (
        "Error.Unsafe",
        "An entry name would write outside the folder, or is not a usable name on every system.",
    ),
    (
        "Error.TooLarge",
        "The data would be longer than the limit once expanded.",
    ),
    (
        "Error.NotFound",
        "The archive has no entry of that name, or a file or folder to read is not there.",
    ),
    ("Error.Argument", "A negative limit."),
    (
        "Error.PermissionDenied",
        "A file or folder may not be read or written.",
    ),
    (
        "Error.Other",
        "Any other failure to read or write a file or folder.",
    ),
    ("Entry", "One entry of an archive, as `list` reports it."),
    (
        "Entry.name",
        "The name as stored, with `/` between the parts.",
    ),
    ("Entry.size", "The size in bytes once expanded."),
    ("Entry.compressed_size", "The size in bytes in the archive."),
    ("Entry.is_dir", "Whether the entry is a folder."),
    ("Entry.crc32", "The CRC-32 of the data."),
    ("Member", "A file to put in an archive with `pack`."),
    (
        "Member.name",
        "The name in the archive. A name ending in `/` is a folder, and its data must be empty.",
    ),
    ("Member.data", "The content."),
    (
        "list",
        "The entries of an archive, in the order they are stored.",
    ),
    (
        "read",
        "The content of the entry with that name (the last, when several have it), checked against its CRC-32. An entry that expands to more than `max_bytes` (256 MiB by default) is `Error.TooLarge`.",
    ),
    (
        "read_up_to",
        "Like `read`, with the largest result you accept, in bytes.",
    ),
    (
        "pack",
        "An archive of the members. The names are checked as `extract_file` checks them, and the times are fixed, so the same members give the same archive.",
    ),
    ("list_file", "Like `list`, for the archive in a file."),
    (
        "read_file",
        "Like `read`, for the archive in a file, with a limit of `max_bytes` (256 MiB by default).",
    ),
    (
        "read_file_up_to",
        "Like `read_up_to`, for the archive in a file.",
    ),
    (
        "extract_file",
        "Writes every entry of the archive in the file below `folder`, which is made when it is missing. All the names are checked before anything is written; one that is empty, absolute, has a `..` part or a backslash, or is a name Windows cannot keep is `Error.Unsafe`. Nothing is written through a symbolic link. All the entries together may expand to at most `max_bytes` (256 MiB by default).",
    ),
    (
        "extract_file_up_to",
        "Like `extract_file`, with the largest total you accept, in bytes.",
    ),
    (
        "create_file",
        "Makes the archive file from the files and folders `names`, given relative to `folder`. A folder is added with everything in it, in the order of the names, and the times are fixed.",
    ),
];

const TERM: Table = &[
    ("Error", "Why a `term` function failed."),
    (
        "Error.NotATerminal",
        "There is no terminal: standard input is not one (`raw`, and `read_event` when the host gave the program its own input), or none of the three standard streams is (`size`, and the switches that write to the terminal).",
    ),
    (
        "Error.EndOfInput",
        "`read_event` found the end of standard input: nothing more will come.",
    ),
    (
        "Error.NotRaw",
        "A switch (`enable_paste`, ...) was asked for while the terminal is not in raw mode: call `raw` first.",
    ),
    (
        "Error.Other",
        "Any other failure, with the system's own wording.",
    ),
    ("Stream", "One of the three standard streams."),
    ("Stream.Stdin", "Standard input."),
    ("Stream.Stdout", "Standard output."),
    ("Stream.Stderr", "Standard error."),
    (
        "KeyCode",
        "What a key is. A character is `Char(c)` as typed (`Char('a')`, `Char('A')` where the terminal says Shift-a, `Char('é')`), so Ctrl-a is `Char('a')` with `ctrl`. Space is `Char(' ')`.",
    ),
    ("KeyCode.Char", "A character."),
    (
        "KeyCode.Enter",
        "Enter (Return), the byte `\\r`. Ctrl-J (`\\n`) is `Char('j')` with `ctrl`.",
    ),
    ("KeyCode.Tab", "Tab. Shift-Tab is `Tab` with `shift`."),
    (
        "KeyCode.Backspace",
        "Backspace: DEL, and BS (which also sets `ctrl`: it is what Ctrl-H and some terminals' Ctrl-Backspace send).",
    ),
    (
        "KeyCode.Esc",
        "Escape. A lone Escape byte is told from the start of a key sequence by waiting 50 milliseconds for more bytes: a terminal sends a sequence in one write, so the rest is there already or within a few milliseconds.",
    ),
    ("KeyCode.Up", "The Up arrow."),
    ("KeyCode.Down", "The Down arrow."),
    ("KeyCode.Left", "The Left arrow."),
    ("KeyCode.Right", "The Right arrow."),
    ("KeyCode.Home", "The Home key."),
    ("KeyCode.End", "The End key."),
    ("KeyCode.PageUp", "The Page Up key."),
    ("KeyCode.PageDown", "The Page Down key."),
    ("KeyCode.Insert", "The Insert key."),
    ("KeyCode.Delete", "The Delete key."),
    (
        "KeyCode.F",
        "A function key: `F(1)` to `F(35)` (terminals send F1 to F20; the Kitty protocol names more).",
    ),
    (
        "Key",
        "A key press and the modifiers held with it. Only Shift, Alt and Ctrl are reported (not Super or the lock keys). A terminal does not say that Shift was held for a letter or a symbol (it sends `A`, `!`), so `shift` is set for those only with the Kitty keyboard protocol (`enable_kitty_keys`) and for the keys that are not characters (arrows, Tab, function keys, ...). Alt is an Escape before the key (or the Kitty protocol's modifier), which is why Alt-Escape is two Escapes and Alt-[ cannot be told from the start of a sequence without the wait for more bytes.",
    ),
    ("Key.code", "Which key."),
    ("Key.shift", "Shift was held."),
    ("Key.alt", "Alt (Option on a Mac) was held."),
    ("Key.ctrl", "Ctrl was held."),
    (
        "Event",
        "Something that happened at the terminal, from `read_event`.",
    ),
    (
        "Event.Key",
        "A key was pressed (a repeat counts as a press; releases are not reported).",
    ),
    (
        "Event.Paste",
        "Text was pasted, as it came: escape sequences in it are text, and line breaks are what the terminal sent (often `\\r`). Only after `enable_paste`: without it a paste is the keys of its characters.",
    ),
    (
        "Event.Resize",
        "The terminal now has this many columns and rows. Only while a `Raw` is held or `read_event` waits; several resizes between two reads are told as one, with the size at the time of the read.",
    ),
    (
        "Event.Focus",
        "The terminal gained (`true`) or lost (`false`) the focus. Only after `enable_focus`.",
    ),
    (
        "Event.Reply",
        "The terminal's answer to a query that nobody is waiting for: a program that wrote a query with `io.write` (or a query that `query` gave up on, and whose reply came late) reads the reply here instead of losing it. While a `query` waits, its replies go to it and are not events.",
    ),
    (
        "Event.Resumed",
        "The program was stopped (SIGTSTP: Ctrl-Z in a shell with job control, `kill -TSTP`) and has been continued in the foreground. (SIGSTOP, from `kill -STOP`, cannot be handled: the terminal stays in raw mode while the program is stopped, and no event is told.) Raw mode and what was switched on (paste, focus, Kitty keys) are as they were, and the screen may not be: redraw it, and call `size()` when the size matters (a `Resize` comes too when it changed). `suspend` does not tell this event: it returns.",
    ),
    (
        "Reply",
        "What a terminal answered to a query, decoded; from `query` and `Event.Reply`. A reply that has no variant of its own is `Other`, with the whole sequence as text.",
    ),
    (
        "Reply.Mode",
        "The answer to a mode query (`CSI ? mode $ p`): the mode, and its state: 0 not known, 1 set, 2 reset, 3 set for good, 4 reset for good.",
    ),
    (
        "Reply.KittyFlags",
        "The flags of the Kitty keyboard protocol in force (the answer to `CSI ? u`).",
    ),
    (
        "Reply.DeviceAttributes",
        "The primary device attributes (the answer to `CSI c`): the terminal's class and the features it lists. `query` ends its list with this one's arrival and leaves it out of the list.",
    ),
    (
        "Reply.CursorPosition",
        "The cursor's row and column, 1-based (the answer to `CSI 6 n`). In `query` with `6n` in its text a `CSI 1 ; n R` is this and not the key F3 with a modifier; outside one it is the key.",
    ),
    (
        "Reply.Osc",
        "An operating system command that the terminal sent back: its number and its text, without the introducer and the terminator (`11` and `rgb:0000/0000/0000` for the background colour).",
    ),
    (
        "Reply.Other",
        "Another reply, as the text of the whole sequence (the escape bytes included): a DCS or APC string, or a CSI the decoder has no meaning for.",
    ),
    (
        "Raw",
        "Raw mode, held for as long as this value lives: dropping it (the script lets go of the last reference) or calling `restore` gives the terminal its mode back, unless another `Raw` still holds it (the outermost one restores). The mode is also given back, and what was switched on is switched off, when the program ends in any way (the end of `main`, `os.exit`, a panic) and, in `colibri run`, before a SIGTERM, SIGHUP or SIGINT ends the process.",
    ),
    (
        "Raw.restore",
        "Lets go of raw mode now. The terminal has its mode back when no other `Raw` holds it. Calling it twice is fine.",
    ),
    (
        "is_tty",
        "Whether the stream is a terminal (a console on Windows). A program that is piped writes plain text instead of escape sequences. The input of a program whose host gave it its own (a test, an embedder) is not one.",
    ),
    (
        "size",
        "The terminal's size as `(columns, rows)`, asked of standard output, then standard error, then standard input. `Error.NotATerminal` when none is a terminal, or the terminal does not know its size.",
    ),
    (
        "raw",
        "Puts the terminal in raw mode and returns the `Raw` that holds it: no echo, no line editing (a key arrives as it is pressed), no keys that raise signals (Ctrl-C, Ctrl-Z and Ctrl-\\ are keys: the program must quit by itself), no flow control (Ctrl-S and Ctrl-Q are keys), `\\r` is not turned into `\\n`. Output processing stays on, so `\\n` is still a line break (a raw program writes lines with `print` as usual). Calls nest: only the outermost `Raw` gives the mode back. `Error.NotATerminal` when standard input is not a terminal, and in a thread task (a task's input is its own, not the terminal: take raw mode and read events on the main thread). On Windows the console is asked for virtual terminal input, so a key arrives as the same bytes as on Unix, and for virtual terminal processing of the output, so that escape sequences written work.",
    ),
    (
        "read_event",
        "Waits for the next event: a key, a paste, a resize, a focus change, a reply of the terminal that no `query` waits for, or the continue after a stop (`Event.Resumed`). Only the coroutine that calls it waits, and a cancel of it takes no input with it, so a timeout is a coroutine that is cancelled when a timer ends first (see the sample). It reads the same standard input as `io.read_line`, one reader for both, in order: what one does not take is there for the other. It works without raw mode too (a terminal then gives a line at a time). `Error.EndOfInput` when standard input ends. A key sequence that this does not know is dropped.",
    ),
    (
        "query",
        "Writes `seq` (a query: `\\u{1b}[?2026$p`, `\\u{1b}]11;?\\u{1b}\\\\`, `\\u{1b}[6n`, ...) to the terminal and gives the replies that come within `timeout` seconds, in order, as `Reply` values. The query is followed by one for the primary device attributes, which every terminal answers, in order: its reply ends the wait early, so a terminal that does not know the query costs no time and gives an empty list, and only one that says nothing at all makes the call wait for the whole `timeout`. Keys typed meanwhile are kept for `read_event`, in order. Needs raw mode (`Error.NotRaw`) and the terminal for input (`Error.NotATerminal`); one query waits at a time (a second is an error), and only the coroutine that calls it waits; a `read_event` in another coroutine waits until the query is over, so the replies are the query's. A cancel of it takes nothing with it: what it had read is for `read_event`. Replies that come after the query gave up (a timeout, a cancel) are not taken for the next query's: they come as `Event.Reply`. If they never come (a program that `hand_over` ran read them), the next query waits for its whole `timeout` once and then takes the answer it got for its own.",
    ),
    (
        "hand_over",
        "Runs `f` with the terminal given back and returns what it returns: raw mode and what was switched on are off, the terminal has the mode it had before `raw()`, and nobody reads the input, so that a program run inside `f` (an editor, `less`, a pager; see `process.Options.terminal`) owns the keys. When `f` ends, by returning or by a panic (which goes on after the terminal is taken again), raw mode and the switches are as they were, and the program redraws. Other coroutines that read events wait for the end of it and get none of what was typed meanwhile. Keys typed before the call that nobody has read yet are still in the terminal's queue and in the reader's buffer, and the program that `f` runs gets them (or they are read after it): call `discard_input` first when they are not meant for it. Outside raw mode `f` just runs. A cancel of the coroutine ends `f` as it ends any other function.",
    ),
    (
        "suspend",
        "Stops the program as Ctrl-Z does and returns when it has been continued, with whether that was in the foreground: `true` when the terminal is the program's again (`fg` in a shell: the mode, the switches and the size are put back, so draw the screen anew), `false` when it was continued in the background (`bg`), where the terminal is the shell's and the program must not draw: it returns without the terminal, and `read_event` tells `Event.Resumed` when the program is brought to the foreground and has it again (draw then). The terminal is given back before the stop, so the shell has an ordinary terminal while the program sleeps. In raw mode Ctrl-Z is a key, so a program that wants the usual behaviour calls this when it sees it. It tells no `Event.Resumed`: the caller redraws as it returns. Outside raw mode the program is stopped as it would be anyway. A program whose process group no shell looks after (started by a program without job control: the group is orphaned) is not stopped, as the system drops the signal, and a program started with SIGTSTP ignored is not either: then the call returns at once. On Windows, which has no job control, it is an error.",
    ),
    (
        "is_foreground",
        "Whether this program's process group owns the terminal (is the foreground job), as `tcgetpgrp` on standard input says. A program that is stopped and continued with `bg` runs in the background and must not draw: this tells it, at any time. `false` when the program has no terminal (standard input is not one, or was given by the host). On Windows, which has no job control, it is `true` whenever the program has one.",
    ),
    (
        "discard_input",
        "Drops the input that was typed and has not been given to the program as an event: what waits in the terminal's input queue (`tcflush` on Unix, `FlushConsoleInputBuffer` on Windows), and what the reader of standard input has taken from it and not delivered (undecoded bytes, the start of a key sequence, the events that a `query` read ahead). Call it just before `hand_over` when the keys typed so far are not meant for the program that `f` runs (an editor): they would be its first input, or this program's after it. `hand_over` does not do it by itself. Keys typed after the call are kept, and so are a resize and an `Event.Resumed` that no read has told yet: only input is dropped. In the background (continued with `bg`) the terminal's queue holds the keys of the job in front and is left alone. It does nothing for a program whose input was given by the host, and it does not touch a reply that a timed out `query` still owes (see `query`).",
    ),
    (
        "enable_paste",
        "Asks the terminal to bracket pastes, so that a paste is one `Event.Paste` and not the keys of its text. Needs raw mode (`Error.NotRaw`); undone when the last `Raw` is restored and at the end of the program. A terminal that does not know it ignores the request.",
    ),
    (
        "disable_paste",
        "Switches `enable_paste` off. Fine when it was not on.",
    ),
    (
        "enable_focus",
        "Asks the terminal to report when it gains or loses the focus, as `Event.Focus`. Needs raw mode; undone with it. A terminal that does not know it ignores the request.",
    ),
    (
        "disable_focus",
        "Switches `enable_focus` off. Fine when it was not on.",
    ),
    (
        "enable_kitty_keys",
        "Asks for the Kitty keyboard protocol's \"disambiguate escape codes\" level: Escape, Ctrl-keys, Alt-keys and the modified keys that a plain terminal makes ambiguous (Ctrl-I and Tab, Ctrl-[ and Escape) arrive as `CSI u` sequences with exact modifiers, and `shift` is reported for characters. Needs raw mode; the terminal's previous level is back with the mode. A terminal that does not know it ignores the request (the keys then arrive as without it: look at what the terminal is, or at whether the keys that matter to you arrive).",
    ),
    (
        "disable_kitty_keys",
        "Switches `enable_kitty_keys` off. Fine when it was not on.",
    ),
];
