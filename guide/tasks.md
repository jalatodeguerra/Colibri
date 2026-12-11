# Coroutines and thread tasks

Colibri has two ways to do several things at once, and they are for different problems.

- A **coroutine** (`go f()`) runs on the same thread as the code that started it, and pauses when
  it waits. Use it when the program spends its time **waiting**: for a timer, a socket, a
  subprocess, another coroutine. Coroutines never run at the same time, so they share objects
  freely and need no locks.
- A **thread task** (`task.run(f)`) runs on a worker thread, in parallel with the program and with
  other tasks. Use it when the program spends its time **computing** and one core is not enough.
  A task has objects of its own, so it shares nothing by default, and needs no locks.

Both are ordinary calls: there is no `async` and no `await`, and a function does not change its
type to wait or to run elsewhere. This page is about how the two fit together. The
[tour](tour.md#coroutines) has the full reference for each.

- [Coroutines in a minute](#coroutines-in-a-minute)
- [Thread tasks](#thread-tasks)
- [A task has its own objects](#a-task-has-its-own-objects)
- [What cannot cross](#what-cannot-cross)
- [Talking: channels](#talking-channels)
- [Sharing data: `Shared` and `Mutex`](#sharing-data-shared-and-mutex)
- [Waiting for a task without stopping anything](#waiting-for-a-task-without-stopping-anything)
- [Choosing](#choosing)

## Coroutines in a minute

`go f(args)` starts `f` and gives a handle at once; the new coroutine runs up to its first `wait`.
`join()` gives its result. While one coroutine waits, the others run, so three one-second waits
take one second, not three.

```colibri
fn fetch(name: str, secs: float) -> str {
    wait(secs)
    return "{name} after {secs}s"
}

fn main() {
    let a = go fetch("slow", 0.2)
    let b = go fetch("fast", 0.1)
    print(b.join())
    print(a.join())
}
```

```output
fast after 0.1s
slow after 0.2s
```

When several waits are over at the same moment (the program was busy, or a test ticks time by a
lot at once), the coroutines resume in the order of their deadlines, and in the order they were
started when the deadlines are equal. A `wait` in `main` keeps its place in that order too: when
the program wakes late, it is over before the coroutines whose waits end after it resume.

A coroutine that computes without waiting holds the thread until it finishes, and everything else
stops with it. That is the moment to reach for a task.

## Thread tasks

`task.run(f)` takes a closure with no parameters, runs it on a worker thread and gives a
`Task[T]`, where `T` is what the closure returns. `join()` waits and gives a `Result[T]`: the
value, or an `err` if the task panicked, ran out of budget or ran out of memory. The program goes
on either way.

The workers are a pool with one thread for each core. Starting a task and copying what it captures
are not free, so give a task real work: a loop over a million items, not one addition.

```colibri
fn sum_to(n: int) -> int {
    let mut total = 0
    for i in 1..=n {
        total += i
    }
    return total
}

fn main() -> Result[()] {
    // Start them all first, then join: they run at the same time.
    let tasks: List[Task[int]] = []
    for n in [1000, 2000, 3000] {
        tasks.push(task.run(fn() => sum_to(n)))
    }
    for t in tasks {
        print(t.join()?)
    }
    return ok(())
}
```

```output
500500
2001000
4501500
```

A task that panics is an `err` for whoever joins it, with the task's name and message, and
`e.cause()` is the task's stack:

```colibri
fn divide(a: int, b: int) -> int {
    return a / b
}

fn main() {
    let bad = task.run(fn() => divide(1, 0))
    match bad.join() {
        ok(v)  => print("value {v}")
        err(e) => print("failed: {e.message()}")
    }
}
```

```output
failed: the task `<closure in main>` panicked: division by zero
```

`done()` says whether a task has ended, and `try_join()` gives its result if it is there and
`none` if not, without waiting. A result can be taken once. Dropping a `Task` without joining it
**detaches** it: it carries on, and its result is thrown away. There is no `cancel`, and a task
that has not ended when the program ends is stopped. (Stopping means that the task ends at its next
safepoint, or at once when it waits: a task in `wait`, in `time.sleep`, in a channel or `join`, or
in a subprocess it waits for (`process.run`, which kills the program) is ended as soon as `main` has
returned, within a fraction of a second, and the program exits. What cannot be interrupted is a
host function that blocks on the outside world, such as a read from standard input: the program
waits for it to return. A task that is stuck there belongs in a coroutine, which `cancel()` can
end.)

A task reads the same standard input as `main`: `io.read_line()` in a task takes the next line
of the process's input, suspends only the coroutine that asks (the rest of the task goes on), and
two reads, in `main` and in any number of tasks, never get the same bytes. So a task can read a
protocol from standard input and pass what it reads on through a channel.

## A task has its own objects

A task is an *isolate*. Everything its closure captures is **copied** to the task when it starts,
and the value it returns is copied back by `join`. Two threads therefore never hold the same
object, which is why none of this needs a lock and why a data race cannot happen. The cost is
that what a task does to a copy stays with the copy:

```colibri
class Counter {
    n: int
}

fn main() -> Result[()] {
    let names = ["a", "b"]
    let t = task.run(fn() {
        names.push("c")
        return names.len()
    })
    print("the task saw {t.join()?}, we still have {names.len()}")

    let c = Counter { n: 1 }
    task.run(fn() { c.n = 99 }).join()?
    print("c.n is still {c.n}")

    // What comes back is a copy too, and it is ours.
    let made = task.run(fn() => Counter { n: 5 }).join()?
    made.n += 1
    print(made.n)
    return ok(())
}
```

```output
the task saw 3, we still have 2
c.n is still 1
6
```

Lists, maps, sets, structs, enums and class objects are copied with everything they hold; shared
parts and cycles inside the copy stay shared and cyclic, and a `weak` reference to something
that was left behind becomes `none`. A copy is not free: the more the closure captures, the more
is copied, so capture what the task needs and no more.

**A captured `let mut` is the mistake to watch for.** A write to it inside the closure would be
made on the task's copy and lost, so the checker refuses it:

```colibri,error
fn main() -> Result[()] {
    let mut total = 0
    task.run(fn() { total += 10 }).join()?
    print(total)
    return ok(())
}
```

Return the value instead, and put it where you want it on this side:

```colibri
fn main() -> Result[()] {
    let mut total = 0
    total += task.run(fn() => 10).join()?
    print(total)
    return ok(())
}
```

```output
10
```

The checker looks at a closure written in the `task.run(...)` call, or kept in a `let` that was
initialised with one. A function value that comes from somewhere else (a parameter, a field) is
not looked into, and a write it makes to a captured variable is lost without a message. A task may
**read** a captured variable, which is a copy, and it sees the value the variable had when the task
started.

## What cannot cross

Anything that is only meaningful on the thread that made it is refused, with the path to the part
that is the problem: at the `task.run` where the checker can see the type, and when the task
starts where it cannot. That covers a host handle such as a `net.Conn`, an iterator, and a
`Coroutine`, `CoGroup`, `Signal` or `Task`. Open the connection inside the task instead; send
plain data, a `Shared` or a `Channel`.

```colibri,error
fn main() -> Result[()] {
    let co = go (fn() => 1)()
    let t = task.run(fn() => co.join())
    print(t.join()?)
    return ok(())
}
```

The module-level state of a program belongs to the main thread. A task may read the program's
`const`s and call functions that use only those; a module-level `let` or `let mut` that a task
reads or writes is an error at the `task.run` where the checker can follow the calls, and a panic
that names the variable where it cannot.

```colibri,error
let mut hits = 0

fn main() -> Result[()] {
    let t = task.run(fn() => hits + 1)
    print(t.join()?)
    return ok(())
}
```

Host functions work in a task only if the host registered them for workers. Under `colibri` the
standard library is registered; a Rust program that embeds Colibri does it with
[`worker_setup`](embedding.md#thread-tasks-in-an-embedded-program). Thread tasks do not exist in a
web build, where `task.run` is a compile error.

## Talking: channels

A `Channel[T]` carries values between tasks and coroutines. The values are **copied** in, as a
task's captures are, and a program that sends something that is more than plain data writes the
copy where it can be seen: `ch.send(job.clone())`. The checker tells you when you forget.

The channel itself is not copied: every closure that captures it holds the same one, from any
thread. Dropping a handle closes nothing, so the sender calls `close()` when it is done, and
`for x in ch` ends when the channel is closed and empty.

`ch.try_send(v)` is a send that never waits: it gives `err` when the channel is full or closed,
which is how a producer drops or counts what it cannot place. `task.select` waits on several
channels at once (see [waiting on several channels](tour.md#waiting-on-several-channels)): it
gives the first one that has a value, or `none` after its `timeout`.

A pool of workers that take jobs from one channel and put results on another is the standard
shape:

```colibri
class Job {
    id: int
    words: List[str]
}

struct Outcome {
    id: int
    count: int
}

fn worker(jobs: Channel[Job], results: Channel[Outcome]) {
    for job in jobs {
        results.send(Outcome { id: job.id, count: job.words.len() })
    }
}

fn main() -> Result[()] {
    let jobs = Channel[Job]()
    let results = Channel[Outcome]()
    let pool: List[Task[()]] = []
    for _ in 0..3 {
        pool.push(task.run(fn() => worker(jobs, results)))
    }
    for id in 1..=5 {
        let words = (0..id).to_list().map(fn(i) => "w{i}")
        jobs.send(Job { id: id, words: words }.clone())
    }
    jobs.close()
    for t in pool {
        t.join()?
    }
    results.close()

    // Which worker took which job is not fixed, so collect and sort.
    let counts = Map[int, int]()
    for r in results {
        counts[r.id] = r.count
    }
    for id in 1..=5 {
        print("job {id}: {counts[id]} words")
    }
    return ok(())
}
```

```output
job 1: 1 words
job 2: 2 words
job 3: 3 words
job 4: 4 words
job 5: 5 words
```

`Channel[T](capacity: n)` holds at most `n` values, and a `send` on a full channel waits, which
keeps a fast producer from running ahead of a slow consumer. A `recv` that nobody will ever answer
is not detected: a task that waits on a channel nobody closes waits for ever, and keeps its worker.
Give the pool enough threads for the tasks that wait on each other.

## Sharing data: `Shared` and `Mutex`

Copying a large table into every task is wasteful when they only read it, and copying a counter is
useless when they all change it. Two types cover those cases, and both are handles that every task
holds without copying them.

**`Shared(x)`** copies `x` once into a frozen value that any thread can read. `s.get()` gives the
calling thread its own copy, built the first time and the same object after. The copy is frozen:
a write to a list, map, set or class object in it is a panic, so tasks cannot disagree.

```colibri
class Table {
    prices: Map[str, int]
}

fn total(s: Shared[Table], items: List[str]) -> int {
    let mut sum = 0
    for item in items {
        sum += s.get().prices.get_or(item, 0)
    }
    return sum
}

fn main() -> Result[()] {
    let s = Shared(Table { prices: {"pen": 3, "ink": 7, "pad": 5} })
    let a = task.run(fn() => total(s, ["pen", "pad"]))
    let b = task.run(fn() => total(s, ["ink", "ink"]))
    print("{a.join()?} {b.join()?}")
    return ok(())
}
```

```output
8 14
```

**`Mutex(x)`** holds a value that threads change one at a time. `m.get()` and `m.set(v)` copy the
value out and in, and `m.with(fn(mut x) { ... })` takes the lock, gives the callback a copy, and
puts the copy back when the callback returns. Use `with` for any change that depends on the old
value: `get` followed by `set` is two operations, and another task can run between them.

```colibri
fn add(m: Mutex[int], n: int) {
    for _ in 0..n {
        m.with(fn(mut x) { x += 1 })
    }
}

fn main() -> Result[()] {
    let m = Mutex(0)
    let a = task.run(fn() => add(m, 500))
    let b = task.run(fn() => add(m, 500))
    a.join()?
    b.join()?
    print("count {m.get()}")
    return ok(())
}
```

```output
count 1000
```

A mutex callback may not take another lock, and may not wait (`wait`, `join`, `recv`), so a thread
that holds a lock never waits for anything and locks cannot deadlock. A panic in the callback
leaves the value as it was. Each operation copies the whole value, so keep what is in a mutex
small, or use many small ones. The [tour](tour.md#mutex) lists every rule.

## Waiting for a task without stopping anything

`join` waits in the way that fits where it is called. In a coroutine it pauses that coroutine
and the others carry on. In `main` it runs the event loop until the task is done, so the coroutines
of the program keep running while `main` waits. Only where neither is possible (a `Drop` hook, a
callback from the host) does it block the thread.

Here a task waits for a signal that a coroutine sends after it has ticked three times. `main`
sits in `join` the whole time, and the coroutine runs:

```colibri
fn tick(n: int, gate: Channel[bool]) {
    for i in 0..n {
        wait(0.01)
        print("tick {i}")
    }
    gate.send(true)
}

fn main() -> Result[()] {
    let gate = Channel[bool]()
    let t = task.run(fn() {
        gate.recv()
        return "the task was released"
    })
    go tick(3, gate)
    print("main waits in join")
    print(t.join()?)
    return ok(())
}
```

```output
main waits in join
tick 0
tick 1
tick 2
the task was released
```

To poll instead, loop on `done()` with a `wait` in it, and take the result with `join()` or
`try_join()`:

```colibri
fn slow(n: int) -> int {
    let mut t = 0
    for i in 0..n {
        t += i
    }
    return t
}

fn main() -> Result[()] {
    let t = task.run(fn() => slow(2000000))
    while !t.done() {
        wait(0.001)
    }
    match t.try_join() {
        some(r) => print(r?)
        none    => print("not ready")
    }
    return ok(())
}
```

```output
1999999000000
```

A task may start tasks and join them. When every worker is busy, a worker that joins a task that
has not started runs it itself, so nested tasks cannot deadlock a pool of any size.

### The limit on background operations

A call that waits on something outside the program (`process.run`, a file operation, an HTTP
request, `net.listen`) is a background operation: it holds a thread of its own until it ends, and
the coroutine or task that made it waits without stopping the others. A program may have 1,024 of
them running at once, counting the main program and every task together. The 1,025th call fails
at once, as a panic that says so ("the program has 1024 background operations running at once
..."), and none of it runs. Nothing queues for a free place, so operations that wait for each other
cannot be stuck behind the limit; finish some before starting more (a loop over ten thousand
files wants a few coroutines that take the files in turn, not one coroutine for each). A host that
embeds Colibri sets the limit with `max_background_operations`
([embedding](embedding.md#budgets-and-the-memory-limit)).

A task that waits for a background operation, or for a socket, counts as waiting like one that
waits on a channel, once the wait has lasted about a second: the pool then lends a thread for the
tasks that would end its wait, so a pool of one thread makes progress. A program whose tasks all
make long background calls can therefore have up to the pool's threads plus its temporary threads
(256) in such calls at once; shorter calls never grow the pool.

## Choosing

| The program is waiting for | Use |
|----------------------------|-----|
| a timer, a socket, an HTTP answer, a subprocess | coroutines: `go`, `wait`, `net`, `http`, `process` |
| a long computation on its own data | `task.run`, then `join` |
| many independent computations | one task each, started before any is joined |
| a stream of work for a fixed set of workers | tasks that loop on a `Channel` |
| a big read-only table | `Shared` |
| a counter or total that several tasks update | `Mutex` and `with` |

Two more rules of thumb. The whole-file functions of `fs` and `time.sleep` hold the thread until
they finish, so a coroutine that needs them while others must go on can do them in a task. And
coroutines are cheaper than tasks by a long way, so a program that starts ten thousand things
that mostly wait wants coroutines.
