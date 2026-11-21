//! Smoke test for the wasmtime fork.
//!
//! Runs wasmtime built without its `std` feature, compiling WebAssembly with
//! Cranelift at run time. Each check below exercises one thing the bare-metal
//! guest depends on. See `platform.rs` for the platform functions this
//! program supplies in the kernel's place.

mod platform;

use wasmtime::{Caller, Config, Engine, Linker, Module, Result, Store, Trap};

const WAT: &str = r#"
(module
  (import "host" "record" (func $record (param i32)))
  (memory (export "memory") 1)

  (func (export "add") (param i32 i32) (result i32)
    local.get 0
    local.get 1
    i32.add)

  ;; Sum of 1..=n, as a loop that only native code finishes quickly.
  (func (export "sum") (param $n i64) (result i64)
    (local $acc i64)
    (block $done
      (loop $next
        (br_if $done (i64.eqz (local.get $n)))
        (local.set $acc (i64.add (local.get $acc) (local.get $n)))
        (local.set $n (i64.sub (local.get $n) (i64.const 1)))
        (br $next)))
    local.get $acc)

  ;; Stores then loads through linear memory.
  (func (export "roundtrip") (param $addr i32) (param $val i32) (result i32)
    (i32.store (local.get $addr) (local.get $val))
    (i32.load (local.get $addr)))

  (func (export "grow") (param i32) (result i32)
    (memory.grow (local.get 0)))

  ;; Calls back into the host three times.
  (func (export "call_host") (param i32)
    (call $record (local.get 0))
    (call $record (i32.add (local.get 0) (i32.const 1)))
    (call $record (i32.add (local.get 0) (i32.const 2))))

  (func (export "trap_unreachable")
    unreachable)

  ;; Reads far outside the single page of memory.
  (func (export "trap_oob") (result i32)
    (i32.load (i32.const 0x7fff_0000)))

  (func (export "div") (param i32 i32) (result i32)
    (i32.div_s (local.get 0) (local.get 1)))
)
"#;

/// State owned by the `Store`, reachable from host functions.
#[derive(Default)]
struct Ctx {
    recorded: Vec<i32>,
}

fn main() -> Result<()> {
    let wasm = wat::parse_str(WAT).expect("valid wat");

    let engine = Engine::new(&Config::new())?;
    check(
        "code is compiled natively, not for the interpreter",
        !engine.is_pulley(),
    );

    // Compiles with Cranelift, in this process, with no `std` in wasmtime.
    let module = Module::new(&engine, &wasm)?;

    let mut linker: Linker<Ctx> = Linker::new(&engine);
    linker.func_wrap(
        "host",
        "record",
        |mut caller: Caller<'_, Ctx>, value: i32| {
            caller.data_mut().recorded.push(value);
        },
    )?;

    let mut store = Store::new(&engine, Ctx::default());
    let instance = linker.instantiate(&mut store, &module)?;

    let add = instance.get_typed_func::<(i32, i32), i32>(&mut store, "add")?;
    check("add(2, 3) == 5", add.call(&mut store, (2, 3))? == 5);

    let sum = instance.get_typed_func::<i64, i64>(&mut store, "sum")?;
    let n = 200_000_000_i64;
    let started = std::time::Instant::now();
    let total = sum.call(&mut store, n)?;
    let elapsed = started.elapsed();
    check("sum(1..=200_000_000) is correct", total == n * (n + 1) / 2);
    println!("     ({n} loop iterations in {elapsed:?})");

    let roundtrip = instance.get_typed_func::<(i32, i32), i32>(&mut store, "roundtrip")?;
    check(
        "store then load through linear memory",
        roundtrip.call(&mut store, (1024, 0x1234_5678))? == 0x1234_5678,
    );

    let grow = instance.get_typed_func::<i32, i32>(&mut store, "grow")?;
    check(
        "memory.grow returns the old size",
        grow.call(&mut store, 3)? == 1,
    );
    check(
        "grown memory is usable",
        roundtrip.call(&mut store, (3 * 65536 + 8, -7))? == -7,
    );

    let call_host = instance.get_typed_func::<i32, ()>(&mut store, "call_host")?;
    call_host.call(&mut store, 40)?;
    check(
        "host function sees and mutates Store data",
        store.data().recorded == [40, 41, 42],
    );

    let trap_unreachable = instance.get_typed_func::<(), ()>(&mut store, "trap_unreachable")?;
    check(
        "`unreachable` is caught as a trap",
        trap_of(trap_unreachable.call(&mut store, ())) == Some(Trap::UnreachableCodeReached),
    );

    // With guard pages, this access is not bounds-checked in generated code:
    // the hardware fault is what turns into the trap.
    let trap_oob = instance.get_typed_func::<(), i32>(&mut store, "trap_oob")?;
    check(
        "out-of-bounds access is caught as a trap",
        trap_of(trap_oob.call(&mut store, ())) == Some(Trap::MemoryOutOfBounds),
    );

    let div = instance.get_typed_func::<(i32, i32), i32>(&mut store, "div")?;
    check(
        "division by zero is caught as a trap",
        trap_of(div.call(&mut store, (1, 0))) == Some(Trap::IntegerDivisionByZero),
    );

    check(
        "the instance still works after trapping",
        add.call(&mut store, (20, 22))? == 42,
    );

    println!("all checks passed");
    Ok(())
}

fn trap_of<T>(result: Result<T>) -> Option<Trap> {
    result.err()?.downcast_ref::<Trap>().copied()
}

fn check(what: &str, ok: bool) {
    println!("{} {what}", if ok { "ok  " } else { "FAIL" });
    if !ok {
        std::process::exit(1);
    }
}
