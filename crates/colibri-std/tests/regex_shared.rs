//! End-to-end tests for sharing `regex.Regex` (`@host(shared)`) across thread tasks (`task.run`),
//! `Channel[regex.Regex]`, and `Shared[regex.Regex]`.

use colibri_runtime as colibri;
use colibri_std::{StdConfig, WorkerStd};

fn run_program(workers: usize, source: &str) -> String {
    let config = StdConfig::default();
    let worker_std = WorkerStd::from_config(&config);
    let out = colibri::SyncBuffer::new();
    let mut vm = colibri::Vm::builder()
        .worker_threads(workers)
        .stdout_shared(Box::new(out.clone()))
        .worker_setup(move |vm| {
            colibri_std::install_worker(vm, &worker_std).expect("the library registers");
        })
        .build();
    colibri_std::install_with(&mut vm, config).expect("the library registers");
    vm.load_source("regex_shared.colibri", source).unwrap();
    vm.run_main().unwrap();
    vm.run_event_loop().unwrap();
    out.contents()
}

#[test]
fn regex_interface_declares_shared_host_class() {
    let mut vm = colibri::Vm::new();
    colibri_std::install(&mut vm).unwrap();
    let text = vm.std_module("regex").interface_text();
    assert!(
        text.contains("@host(shared) class Regex {}\n"),
        "expected `@host(shared) class Regex {{}}` in:\n{text}"
    );
}

#[test]
fn regex_captured_in_concurrent_task_run_workers() {
    let out = run_program(
        4,
        r#"
import regex

fn main() -> Result[()] {
    let re = regex.compile("(?<word>[a-z]+)-(?<num>[0-9]+)")?
    let inputs = ["alpha-1", "beta-22", "nope", "gamma-333", "delta-4444", "123"]
    let mut tasks = []
    for s in inputs {
        tasks.push(task.run(fn() -> str {
            if !re.alive() {
                return "dead"
            }
            return match re.captures(s) {
                some(c) => "{c.named(\"word\").expect(\"word\")}:{c.named(\"num\").expect(\"num\")}",
                none => "none",
            }
        }))
    }
    let mut results = []
    for t in tasks {
        results.push(t.join()?)
    }
    assert(re.is_match("omega-9"))
    print(results.join(","))
    return ok(())
}
"#,
    );
    assert_eq!(out, "alpha:1,beta:22,none,gamma:333,delta:4444,none\n");
}

#[test]
fn regex_returned_from_task_run_works_on_main_and_preserves_dedup() {
    let out = run_program(
        2,
        r##"
import regex

fn main() -> Result[()] {
    let t = task.run(fn() -> Result[regex.Regex] => regex.compile("[0-9]+"))
    let re = t.join()??
    assert(re.alive())
    assert_eq(re.pattern(), "[0-9]+")
    assert_eq(re.replace_all("a1b22c", "#"), "a#b#c")

    let t_pair = task.run(fn() -> (regex.Regex, regex.Regex) => (re, re))
    let (a, b) = t_pair.join()?
    assert(a is b)
    assert_eq(a.find("x99y").expect("match").text, "99")
    print("ok")
    return ok(())
}
"##,
    );
    assert_eq!(out, "ok\n");
}

#[test]
fn regex_sent_through_channel() {
    let out = run_program(
        2,
        r#"
import regex

struct Job {
    re: regex.Regex,
    text: str,
}

fn main() -> Result[()] {
    let ch = Channel[regex.Regex]()
    let jobs = Channel[Job]()
    let out_ch = Channel[str]()

    let worker = task.run(fn() -> Result[()] {
        let compiled = ch.recv().expect("regex from main")
        assert(compiled.alive())
        let job = jobs.recv().expect("job from main")
        let found = compiled.find(job.text).expect("match").text
        let count = job.re.find_all(job.text).len()
        out_ch.send("{found}:{count}")
        return ok(())
    })

    let re = regex.compile("[0-9]+")?
    ch.send(re)
    jobs.send(Job { re: re, text: "v10-v200-v3" })
    worker.join()??
    let summary = out_ch.recv().expect("summary")
    print(summary)
    return ok(())
}
"#,
    );
    assert_eq!(out, "10:3\n");
}

#[test]
fn regex_stored_in_shared_and_read_from_workers() {
    let out = run_program(
        3,
        r#"
import regex

fn main() -> Result[()] {
    let re = regex.compile("^item-[0-9]+$")?
    let shared_re = Shared(re)

    let mut tasks = []
    for i in 0..6 {
        tasks.push(task.run(fn() -> bool {
            let r = shared_re.get()
            let r_again = shared_re.get()
            assert(r is r_again)
            assert(r.alive())
            return r.is_match("item-{i}")
        }))
    }
    for t in tasks {
        assert(t.join()?)
    }
    assert(shared_re.get().is_match("item-42"))
    assert(!shared_re.get().is_match("bad"))
    print(shared_re.get().pattern())
    return ok(())
}
"#,
    );
    assert_eq!(out, "^item-[0-9]+$\n");
}
