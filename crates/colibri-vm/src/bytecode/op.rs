//! Bytecode instructions ([`Op`]) and jump-slot inspection.

use colibri_check::hir::MathFn;

use super::Reg;

/// One instruction: eight bytes (asserted below). Operands are registers (`u16`), constant
/// indices (`u32`), site indices (`u16`) and relative jumps (`i32`, or `i16` for the fused
/// compare-and-branch forms; the compiler falls back to unfused code when a jump is too far).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    // ---- loads, moves, drops ----
    /// `d = ()`.
    LoadUnit {
        d: Reg,
    },
    LoadBool {
        d: Reg,
        b: bool,
    },
    LoadInt {
        d: Reg,
        i: i32,
    },
    /// `d = consts[k]`.
    LoadK {
        d: Reg,
        k: u32,
    },
    /// `d = s.clone()` (a reference bump for heap values).
    Copy {
        d: Reg,
        s: Reg,
    },
    /// `d = take(s)`: `s` is left `()`.
    Move {
        d: Reg,
        s: Reg,
    },
    /// Releases the value in `r` and leaves `()`.
    Drop {
        r: Reg,
    },
    /// Drops a string or bytes value: nothing can observe when it dies, so no `release`.
    DropInert {
        r: Reg,
    },
    /// Releases `r+n-1` down to `r`, newest first (a run of temporaries at a statement end).
    DropN {
        r: Reg,
        n: u16,
    },
    /// Only in code compiled for `--profile-rc` (`CompileEnv::count_rc`): adds one to the count
    /// of `kind` at this instruction's line for each of the registers `r..r+n` that holds a
    /// value with a reference count. It changes nothing else.
    Count {
        r: Reg,
        n: u16,
        kind: RcKind,
    },

    // ---- locals and cells ----
    /// `l = take(s)`, releasing the value `l` held.
    StoreLocal {
        l: Reg,
        s: Reg,
    },
    /// `l = Cell(take(s))`: binds a local whose storage is a cell.
    NewCell {
        l: Reg,
        s: Reg,
    },
    /// `d = clone of the cell in l`.
    CellGet {
        d: Reg,
        l: Reg,
    },
    /// Writes `take(s)` into the cell in `l`, releasing the old content.
    CellSet {
        l: Reg,
        s: Reg,
    },
    /// Replaces the cell in `r` by its content (a `mut self` parameter that was captured).
    UnwrapCell {
        r: Reg,
    },

    // ---- globals ----
    GetGlobal {
        d: Reg,
        g: u32,
    },
    /// Like `GetGlobal` for a script value that may not be initialised yet.
    GetGlobalChecked {
        d: Reg,
        g: u32,
    },
    /// Panics when the script value `g` is not initialised (the use of a global as a place).
    CheckGlobal {
        g: u32,
    },
    /// `globals[g] = take(s)`, releasing the old value.
    SetGlobal {
        g: u32,
        s: Reg,
    },
    /// Stores the initial value of the script value `g` and marks it initialised.
    InitGlobal {
        g: u32,
        s: Reg,
    },
    /// Calls the initialiser body of global `g` with no arguments; the window starts at `base`.
    CallInit {
        d: Reg,
        base: Reg,
        g: u16,
    },

    // ---- integer fast path (`int`, 64 bits, checked) ----
    AddI {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    SubI {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    MulI {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    DivI {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    RemI {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    AddIK {
        d: Reg,
        a: Reg,
        i: i16,
    },
    /// `d = a * i`, checked.
    MulIK {
        d: Reg,
        a: Reg,
        i: i16,
    },
    /// `d = a / i`; the compiler only emits it for an `i` that is neither 0 nor -1.
    DivIK {
        d: Reg,
        a: Reg,
        i: i16,
    },
    /// `d = a % i`; the compiler only emits it for an `i` that is neither 0 nor -1.
    RemIK {
        d: Reg,
        a: Reg,
        i: i16,
    },
    /// `d = a == i`.
    EqIK {
        d: Reg,
        a: Reg,
        i: i16,
    },
    /// `d = a != i`.
    NeIK {
        d: Reg,
        a: Reg,
        i: i16,
    },
    NegI {
        d: Reg,
        a: Reg,
    },
    LtI {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    LeI {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    EqI {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    NeI {
        d: Reg,
        a: Reg,
        b: Reg,
    },

    // ---- float fast path ----
    AddF {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    SubF {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    MulF {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    DivF {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    NegF {
        d: Reg,
        a: Reg,
    },
    LtF {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    LeF {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    EqF {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    NeF {
        d: Reg,
        a: Reg,
        b: Reg,
    },

    // ---- generic operators (core `Operators`) ----
    Not {
        d: Reg,
        a: Reg,
    },
    /// `d = a op b` for the `BinOp` of the site named by the next instruction (`Site`), through
    /// core (operands are cloned). Four 16-bit operands do not fit one instruction.
    Binary {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    /// The operand word of the instruction before it; never executed on its own.
    Site {
        site: u16,
    },
    Unary {
        d: Reg,
        a: Reg,
        site: u16,
    },

    // ---- control ----
    Jmp {
        off: i32,
    },
    JmpIf {
        r: Reg,
        off: i32,
    },
    JmpIfNot {
        r: Reg,
        off: i32,
    },
    /// A back edge: `steps` budget steps, then a jump. `steps` is one for the edge plus the count of
    /// the `Step` that opens the target, which the jump then skips (`off` already lands after it;
    /// `resolve_back_edges` (in the compiler) fills both in once the code is complete). `0` means "not
    /// resolved": the loop looks at the target when it runs.
    Loop {
        off: i32,
        steps: u8,
    },
    /// Charges `n` budget steps (one per statement of a straight-line run).
    Step {
        n: u32,
    },
    /// Debug mode only (`Machine::set_debug`): the start of a block's tail expression, which has
    /// no `Step` of its own. It charges nothing and does nothing but give a breakpoint and a
    /// step something to stop at; it is in the statement table like a `Step`.
    Mark,
    /// Debug mode only: stands in the code for the `Step` (or `Mark`) of a statement that has a
    /// breakpoint, which the chunk's patch number `id` keeps (`Chunk::patches`). The debugger
    /// is called, then the original instruction runs. Never in a chunk's code until the debugger
    /// puts it there (`crate::debug`).
    Breakpoint {
        id: u32,
    },
    /// Fused compare and branch: jumps unless the comparison holds.
    JmpNotLtI {
        a: Reg,
        b: Reg,
        off: i16,
    },
    JmpNotLeI {
        a: Reg,
        b: Reg,
        off: i16,
    },
    JmpNotEqI {
        a: Reg,
        b: Reg,
        off: i16,
    },
    JmpNotNeI {
        a: Reg,
        b: Reg,
        off: i16,
    },
    /// The same against a small constant.
    JmpNotLtIK {
        a: Reg,
        k: i16,
        off: i16,
    },
    JmpNotLeIK {
        a: Reg,
        k: i16,
        off: i16,
    },
    JmpNotGtIK {
        a: Reg,
        k: i16,
        off: i16,
    },
    JmpNotGeIK {
        a: Reg,
        k: i16,
        off: i16,
    },
    JmpNotEqIK {
        a: Reg,
        k: i16,
        off: i16,
    },
    JmpNotNeIK {
        a: Reg,
        k: i16,
        off: i16,
    },

    // ---- `for` over an integer range ----
    /// `i += 1`; if `i < end`, budget step and jump back by `off`. (`end` is not stepped past.)
    /// `steps` as for [`Op::Loop`].
    ForRangeNext {
        i: Reg,
        end: Reg,
        off: i16,
        steps: u8,
    },
    /// Inclusive: if `i == end` the loop is over, else `i += 1`, budget step and jump back.
    ForRangeNextIncl {
        i: Reg,
        end: Reg,
        off: i16,
        steps: u8,
    },

    // ---- calls ----
    /// Calls the function of the site with the window starting at register `base` (the
    /// arguments are `base..`); the result goes to `d`.
    Call {
        d: Reg,
        base: Reg,
        site: u16,
    },
    /// Calls a function of the prelude (`Site::Hidden`): a closure built-in written in Colibri, or a
    /// helper of one. It costs what the native built-in costs, which is all the budget the
    /// built-in takes: the site's `work` is charged here, as core charges it, and neither the
    /// call nor anything the prelude's own code does is.
    CallHidden {
        d: Reg,
        base: Reg,
        site: u16,
    },
    /// `CallValue` for a function value that sits in register `f`, outside the window: the
    /// arguments are `base..`, and nothing is copied. Only the prelude's code uses it.
    CallValueIn {
        d: Reg,
        f: Reg,
        base: Reg,
    },
    /// Calls the host function of the site (`Site::Host`) with owned copies of the arguments in
    /// `base..`, which stay where they are for the caller to drop; the result goes to `d`.
    CallHost {
        d: Reg,
        base: Reg,
        site: u16,
    },
    /// Calls the function value in `base` (a function or a closure) with the arguments
    /// `base+1..`: the callee's window starts at `base + 1`.
    CallValue {
        d: Reg,
        base: Reg,
    },
    /// Calls method `method` of an interface on the receiver in `base` (a value whose
    /// implementation is found from its runtime type, or an interface value); the arguments
    /// follow it. The site holds the inline cache.
    CallBound {
        d: Reg,
        base: Reg,
        site: u16,
    },
    /// The same for a receiver that is statically an interface value.
    CallDyn {
        d: Reg,
        base: Reg,
        site: u16,
    },
    /// A `mut self` interface call: the receiver was copied from its place into `base`; the
    /// callee's window starts at `base + 1`, where the receiver is unwrapped from an interface
    /// value (`base` keeps its shell). `Rewrap` puts the final value back.
    CallIfaceInout {
        d: Reg,
        base: Reg,
        site: u16,
    },
    /// Boxes the value in `recv` again as the interface value whose shell is in `shell` (or
    /// moves it there when the receiver was not an interface value).
    Rewrap {
        shell: Reg,
        recv: Reg,
    },
    /// The operator of an interface (`a + b` on a type parameter) on the operands `base..`.
    CallOperator {
        d: Reg,
        base: Reg,
        site: u16,
    },
    /// `d = closure of the site`: captures read from the registers of the running frame.
    MakeClosure {
        d: Reg,
        site: u16,
    },
    /// Returns the value in `s` (moved).
    Return {
        s: Reg,
    },
    /// Returns a copy of `s`, which stays in its register: `Copy t s; Return t` as one
    /// instruction (`fuse_returns`). The `Return` after it stays in the code and runs when
    /// something jumps to it.
    ReturnCopy {
        s: Reg,
    },
    ReturnUnit,

    // ---- output and strings ----
    /// Prints the value in `r` and a newline (the value stays in `r`).
    Print {
        r: Reg,
    },
    /// `d = show(r)`.
    Show {
        d: Reg,
        r: Reg,
    },
    /// `d = format(r, spec of the site)`.
    Format {
        d: Reg,
        r: Reg,
        site: u16,
    },
    /// `d = show(base) ++ show(base+1) ++ .. ++ show(base+n-1)`.
    StrConcat {
        d: Reg,
        base: Reg,
        n: u16,
    },

    // ---- intrinsics and conversions ----
    /// The intrinsic of the site on the arguments `base..base+argc`, which it consumes.
    Intrinsic {
        d: Reg,
        base: Reg,
        site: u16,
    },
    /// The built-in of the site (core `Builtins::builtin`) on references of its own to the
    /// arguments `base..base+argc`, which stay in the window for the caller to drop.
    Builtin {
        d: Reg,
        base: Reg,
        site: u16,
    },
    /// `l.push(take(v))` on the list in `l`: refused while the list is held.
    ListPush {
        l: Reg,
        v: Reg,
    },
    /// `d = l.len()`.
    ListLen {
        d: Reg,
        l: Reg,
    },
    /// `d = s.len()` (bytes of a `str`).
    StrLen {
        d: Reg,
        s: Reg,
    },
    /// `l.push(v)` where `v` is a temporary the list takes over (it is left `()`).
    ListPushMove {
        l: Reg,
        v: Reg,
    },
    /// `d = s.starts_with(p)`.
    StrStartsWith {
        d: Reg,
        s: Reg,
        p: Reg,
    },
    /// `d = s.starts_with(k)`, `k` a string constant.
    StrStartsWithK {
        d: Reg,
        s: Reg,
        k: u16,
    },
    /// `d = coerce(s)` for the coercion of the site (a clone of `s` is converted).
    Coerce {
        d: Reg,
        s: Reg,
        site: u16,
    },

    // ---- heap values ----
    /// `d = Struct { site fields }`: the fields are cloned from the registers of the site.
    NewStruct {
        d: Reg,
        site: u16,
    },
    /// `d = new class object` (tracked for the leak detector).
    NewObject {
        d: Reg,
        site: u16,
    },
    NewVariant {
        d: Reg,
        site: u16,
    },
    /// `d = some(new class object)`: `NewObject` and `NewVariant` of `some` in one instruction,
    /// for a value that goes straight into a local that outlives the statement. The site is
    /// the object's (`Site::Object`); the object is never in a register of its own.
    NewSomeObj {
        d: Reg,
        site: u16,
    },
    NewTuple {
        d: Reg,
        site: u16,
    },
    NewList {
        d: Reg,
        site: u16,
    },
    /// `d = {}`: an empty map, filled by `MapInsert`.
    NewMap {
        d: Reg,
    },
    /// Inserts the entry `k: v` into the map in `m` the way a map literal does (a key that a
    /// user `Eq` calls equal to a stored one is that key).
    MapInsert {
        m: Reg,
        k: Reg,
        v: Reg,
    },
    NewRange {
        d: Reg,
        a: Reg,
        b: Reg,
        incl: bool,
    },
    /// `d = s.<path of the site>`: a clone of the part a struct or tuple projection selects.
    GetPath {
        d: Reg,
        s: Reg,
        site: u16,
    },
    /// `d = s.<field idx>`: a clone of a field of the struct in `s` (`GetPath` of one field).
    GetField {
        d: Reg,
        s: Reg,
        idx: u16,
    },
    /// `d = field idx of the class object in o`.
    ObjGet {
        d: Reg,
        o: Reg,
        idx: u16,
    },
    /// `d = weak(take(s))`: the strong value is released.
    ToWeak {
        d: Reg,
        s: Reg,
    },
    /// `d = upgrade of the weak value in s` as `T?`.
    FromWeak {
        d: Reg,
        s: Reg,
    },

    // ---- places and the mutation guard (vm-plan §1.3, §2.5) ----
    /// `d = the part of the place that the next instruction's site names`, a clone. The anchor
    /// operands are registers: `a` is the local, object, list or map, `b` the list index or map
    /// key, as the anchor kind of the site says.
    PlaceGet {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    /// Like `PlaceGet`, but the part is moved out and `()` is left behind (a `mut self`
    /// receiver on a path of a local).
    PlaceTake {
        d: Reg,
        a: Reg,
        b: Reg,
    },
    /// Writes `take(v)` into the place the next instruction's site names, and releases what it
    /// replaced. A guarded site refuses to write while the collection is iterated or has a place
    /// held; a map entry that does not exist yet is added when the path is empty.
    PlaceSet {
        a: Reg,
        b: Reg,
        v: Reg,
    },
    /// Takes the place hold of the collection the next instruction's site names: it pushes a guard
    /// token on the fiber's hold stack.
    PlaceHold {
        a: Reg,
    },
    /// Releases the newest hold of the fiber's hold stack.
    Unhold,
    /// `d = xs[i]` for the list in `l` and the integer in `i`: a clone of the element, a panic
    /// when the index is out of bounds. (`PlaceGet` with an empty path, without the site.)
    ListGetAt {
        d: Reg,
        l: Reg,
        i: Reg,
    },
    /// `xs[i] = take(v)`: refused while the list is held, a panic out of bounds; the old element
    /// is released.
    ListSetAt {
        l: Reg,
        i: Reg,
        v: Reg,
    },
    /// `d = m[k]`: a clone of the value, a panic when the key is missing.
    MapGetAt {
        d: Reg,
        m: Reg,
        k: Reg,
    },
    /// `m[k] = take(v)`: refused while the map is held; adds the entry when the key is missing.
    MapSetAt {
        m: Reg,
        k: Reg,
        v: Reg,
    },
    /// `l.<path of the site> = take(s)` on a local that is a plain slot: the struct or tuple is
    /// made unique along the path, the old part is released.
    SetPath {
        l: Reg,
        s: Reg,
        site: u16,
    },
    /// `l.<field idx> = take(s)` on a local that holds a struct (`SetPath` of one field).
    SetField {
        l: Reg,
        s: Reg,
        idx: u16,
    },
    /// `l.<idx> += b` on a local that holds a struct whose field is a `float`: one
    /// instruction for `GetField`, `AddF` and `SetField` (the old field is read after `b`).
    FieldAddF {
        idx: u8,
        l: Reg,
        b: Reg,
    },
    /// `l.<idx> -= b` on a local that holds a struct whose field is a `float`: one
    /// instruction for `GetField`, `SubF` and `SetField` (the old field is read after `b`).
    FieldSubF {
        idx: u8,
        l: Reg,
        b: Reg,
    },
    /// `l.<idx> *= b` on a local that holds a struct whose field is a `float`: one
    /// instruction for `GetField`, `MulF` and `SetField` (the old field is read after `b`).
    FieldMulF {
        idx: u8,
        l: Reg,
        b: Reg,
    },
    /// `l.<idx> /= b` on a local that holds a struct whose field is a `float`: one
    /// instruction for `GetField`, `DivF` and `SetField` (the old field is read after `b`).
    FieldDivF {
        idx: u8,
        l: Reg,
        b: Reg,
    },
    /// `l.<idx> += b` on a local that holds a struct whose field is an `int`, checked: one
    /// instruction for `GetField`, `AddI` and `SetField` (the old field is read after `b`).
    FieldAddI {
        idx: u8,
        l: Reg,
        b: Reg,
    },
    /// `l.<idx> -= b` on a local that holds a struct whose field is an `int`, checked: one
    /// instruction for `GetField`, `SubI` and `SetField` (the old field is read after `b`).
    FieldSubI {
        idx: u8,
        l: Reg,
        b: Reg,
    },
    /// `l.<idx> *= b` on a local that holds a struct whose field is an `int`, checked: one
    /// instruction for `GetField`, `MulI` and `SetField` (the old field is read after `b`).
    FieldMulI {
        idx: u8,
        l: Reg,
        b: Reg,
    },
    /// `d = l.<idx> + b` for a struct in `l` with a `float` field: the pair `GetField`, `AddF`
    /// that the compiler leaves in place after it. When `l` holds a struct, the field and `b`
    /// are floats, this does both and skips the pair's second instruction; otherwise it only does
    /// the `GetField` it stands in for, and the instruction that follows runs as it is. Only
    /// [`fuse_field_ops`](crate::compile) makes these (in code that is not a leaf and not for a
    /// debugger).
    AddFieldF {
        idx: u8,
        d: Reg,
        l: Reg,
        b: Reg,
    },
    /// `d = l.<idx> - b`, as `AddFieldF`.
    SubFieldF {
        idx: u8,
        d: Reg,
        l: Reg,
        b: Reg,
    },
    /// `d = l.<idx> * b`, as `AddFieldF`.
    MulFieldF {
        idx: u8,
        d: Reg,
        l: Reg,
        b: Reg,
    },
    /// `d = l.<idx> / b`, as `AddFieldF`.
    DivFieldF {
        idx: u8,
        d: Reg,
        l: Reg,
        b: Reg,
    },
    /// `l.<dst> += l.<src> * b` for a `float` struct field read and written: the triple
    /// `GetField`, `MulF`, `FieldAddF`. It runs when the struct in `l` is held alone and the
    /// fields and `b` are floats, and skips the other two instructions; else it only does the `GetField` it stands in for
    /// and they run (the copy of a shared struct is theirs).
    FieldAddMulF {
        dst: u8,
        src: u8,
        l: Reg,
        b: Reg,
    },
    /// `l.<dst> -= l.<src> * b`, as `FieldAddMulF`.
    FieldSubMulF {
        dst: u8,
        src: u8,
        l: Reg,
        b: Reg,
    },
    /// `d = the key the map in `m` stores for the key in `k``: another key when a user `Eq` says
    /// the two are equal, else a clone of `k`.
    CanonKey {
        d: Reg,
        m: Reg,
        k: Reg,
    },
    /// Holds the iteration guard of the list, map or set in `r` (a `for` loop's).
    HoldIter {
        r: Reg,
    },
    /// Holds the place guard of the list in `r`, named by the site (a `for mut` loop's).
    HoldListPlace {
        r: Reg,
        site: u16,
    },
    /// `HoldListPlace` of a `for mut` loop that may lend the element slot (see `ForListNextLend`):
    /// it also leaves `true` in `r + 3` when nothing but the source local and `r` holds the list,
    /// `false` otherwise.
    HoldListLend {
        r: Reg,
        site: u16,
    },

    // ---- `for` over collections and iterators ----
    // Each loop keeps its source in `a` and its position in `a + 1`. When an item is there, the
    // instruction charges a budget step, puts the item in `d` and skips the next instruction
    // (a jump to the end of the loop); else the next instruction runs.
    ForListNext {
        d: Reg,
        a: Reg,
    },
    /// `for mut` over a list: also leaves a clone of the item in `a + 2`.
    ForListNextVar {
        d: Reg,
        a: Reg,
    },
    /// `for mut` over a list that may lend the slot (the loop's `r + 3` says): the item is moved
    /// out of the list, which keeps `()` in its place until `ForWriteBackLend`, so the binding
    /// holds the only reference and a field write does not copy the struct. When `r + 3` is
    /// `false` it is `ForListNextVar`.
    ForListNextLend {
        d: Reg,
        a: Reg,
    },
    /// The item is the tuple `(key, value)`.
    ForMapNext {
        d: Reg,
        a: Reg,
    },
    ForSetNext {
        d: Reg,
        a: Reg,
    },
    /// The source is an iterator value (position unused).
    ForIterNext {
        d: Reg,
        a: Reg,
    },
    /// The end of an iteration of `for mut`: takes the final value of the binding `l`, and
    /// writes it into the list `a` at the index before the one in `a + 1` unless it is the
    /// element `a + 2` already is; releases both.
    ForWriteBack {
        l: Reg,
        a: Reg,
    },
    /// `ForWriteBack` of a loop that may have lent the slot: puts the binding back into it (the
    /// slot holds `()`); when `a + 3` is `false` it is `ForWriteBack`.
    ForWriteBackLend {
        l: Reg,
        a: Reg,
    },

    // ---- patterns (vm-plan §2.7) ----
    // A test is followed by a `Jmp` to where a failed test goes: a test that holds skips it.
    /// The enum value in `r` is the variant `v`.
    TestVariant {
        r: Reg,
        v: u32,
    },
    /// The integer in `r` equals `k` (a `u64` too, when `k` is not negative).
    TestInt {
        r: Reg,
        k: i32,
    },
    /// The value in `r` matches the literal of the site.
    TestLit {
        r: Reg,
        site: u16,
    },
    /// The value in `r` lies in the range of the site.
    TestRange {
        r: Reg,
        site: u16,
    },
    /// The value in `r` equals the module-level constant `g`. Panics when the comparison gave up
    /// (the values nest too deeply).
    TestConst {
        r: Reg,
        g: u32,
    },
    /// `d = part i of s`: a clone of the field of a struct or class object, the element of a
    /// tuple, or the payload of an enum value.
    Unpack {
        d: Reg,
        s: Reg,
        i: u16,
    },
    /// `Unpack t s i; Move l t` as one instruction on the `Unpack` (`fuse_unpacks`): the part
    /// goes straight to `l`, and the `Move` after it is skipped. It stands in the place of the
    /// `Unpack` (which is gone), so a value of another shape is an internal error here.
    UnpackMove {
        l: Reg,
        s: Reg,
        i: u16,
    },

    // ---- unwinding (vm-plan §2.4) ----
    /// Jumps over a deferred statement when the budget grace is used up.
    SkipIfDead {
        off: i32,
    },
    /// Statement end: folds the panics of `Drop` hooks that ran meanwhile into a panic.
    CheckHooks,
    /// `Drop { r }` followed by `CheckHooks`: the commonest pair at the end of a statement.
    DropCheck {
        r: Reg,
    },
    /// The same inside a landing pad: folds them into the panic on its way out.
    FoldHooks,
    /// The end of a landing pad: the frame's panic goes on to its caller.
    Resume,

    // ---- `for` over an iterator that may be a user implementation ----
    /// When the iterator in `a` is a boxed user iterator whose `next` is Colibri code, skips the
    /// next instruction; else falls through.
    IterIsUser {
        a: Reg,
    },
    /// Calls `next` of the user iterator in `a`: the receiver is unwrapped into `w` (the
    /// callee's window starts there), the interface value's shell stays in `a`, the result
    /// goes to `w - 1`.
    IterNextCall {
        a: Reg,
        w: Reg,
    },
    /// After `next` returned: the receiver goes back into the shell in `a`; when the result in
    /// `w - 1` is `some(item)` the item is in `d`, a budget step is charged and the next
    /// instruction is skipped; on `none` the loop is over.
    IterNextEnd {
        d: Reg,
        a: Reg,
        w: Reg,
    },

    /// Fills the end of every chunk ([`PAD`](super::PAD) of them). Nothing jumps to one and a real instruction
    /// falls into the first only if the compiler ended the code without a return; it raises an
    /// internal error and never advances, so the dispatch loop can fetch without a bounds check.
    Trap,
    /// A node the VM does not compile yet: panics with the site's message when executed. Since
    /// step 11 no program the checker accepts reaches it (every construct compiles), so no test
    /// can name a program for it; it stays for what the checker may add, and the refusal that
    /// can still happen, of a host call that can wait, is pinned by
    /// `colibri-runtime/tests/vm_refusals.rs`.
    Unsupported {
        site: u16,
    },
    /// The coroutine running `wait_until` pauses until it is next resumed, then goes on (the
    /// loop that follows runs the condition again). The check before the loop has made sure
    /// that this is a coroutine that may pause.
    SuspendReady,

    // ---- coroutines (vm-plan §2.8) ----
    /// `d = go call(..)` or `d = group.go(call(..))`: the site says what is called; the
    /// window starting at `base` holds the group (when the site has one) and the call's
    /// arguments. The new coroutine runs until it first pauses, then `d` holds its handle.
    Go {
        d: Reg,
        base: Reg,
        site: u16,
    },
    /// `wait`, `wait_real` or `wait_for` of the operand in `a`: the running coroutine pauses
    /// and goes on with the next instruction when it is resumed. On the main fiber `wait` runs
    /// the event loop instead. Resuming it with a cancel unwinds from here.
    Pause {
        a: Reg,
        kind: PauseKind,
    },
    /// `join`, `join_result` or `join_all` of the handle in `a`. A pause here runs the
    /// instruction again when the coroutine is resumed, which looks at the handle once more.
    Join {
        d: Reg,
        a: Reg,
        kind: JoinKind,
    },
    /// `send` or `recv` of a channel: the window at `base` holds the channel (and, for a send,
    /// the value). A channel that makes it wait pauses the coroutine, and the instruction runs
    /// again when it is resumed, which takes up its place in the channel once more.
    Chan {
        d: Reg,
        base: Reg,
        kind: ChanKind,
    },
    /// An element of a `Buffer`, or its length (real-time design §3.4); `kind` says which:
    /// `BufGet` is `x = b[i]`, the element as a scalar of its type (`f32` as an `f32`, `float` as
    /// a `float`, `i32`, `int` and `u8` as an `int`); `BufGetW` is `x = float(b[i])` of an `f32`
    /// buffer; `BufSet` is `b[i] = x` with `x` of the element type; `BufSetN` is `b[i] = f32(x)`
    /// of an `f32` buffer and a `float` `x`; `BufLen` is `x = b.len()` (`i` unused). An index out
    /// of range panics, and so does a write to a frozen buffer. One instruction with a kind, as
    /// for `Pause`, `Join` and `Chan`: five more variants changed the code of the interpreter
    /// loop (one instruction more per iteration of a counted loop, measured), one does not.
    Buf {
        kind: BufKind,
        x: Reg,
        b: Reg,
        i: Reg,
    },
    /// A method of an `Atomic[T]`, a `ParamValues` or a `Ring` (real-time design 8.4); `kind` says
    /// which (`RingPush`, `RingPopInto` and `RingPopOr` are `x = h.m(a)`).
    /// `h` is the handle (a `Value::Sync`), `x` the result, `a` the argument, and a second
    /// argument is in `a + 1` (`CompareExchange`, `ParamSet`): `x = h.load()`; `h.store(a)`;
    /// `x = h.swap(a)`; `x = h.fetch_add(a)`; `x = h.compare_exchange(a, a + 1)`; `x = h.get(a)`;
    /// `h.set(a, a + 1)`; `x = h.len()`. A store and a `set` leave `x` alone. A parameter id outside
    /// the table panics. One instruction with a kind, as `Buf`: the access is a load of the
    /// handle's payload pointer and an atomic access, with no lookup.
    Sync {
        kind: SyncKind,
        x: Reg,
        h: Reg,
        a: Reg,
    },
    /// `d = f(a)` or `d = f(a, b)` of `float`s (real-time design §4): one instruction for all
    /// nineteen math functions, whose `libm` call is out of line (`colibri_core::num::math`).
    /// A unary function leaves `b == a`. No site lookup, no argument window, no allocation, and
    /// it cannot fail. One instruction with a kind, as `Buf`: one more variant per function
    /// would move the code of the interpreter loop.
    Math {
        f: MathFn,
        d: Reg,
        a: Reg,
        b: Reg,
    },
}

/// What an [`Op::Count`] counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RcKind {
    /// A reference taken for a register: a copy, a literal, a global, a field, an element or
    /// the item of a `for` read into a register.
    Copy,
    /// A reference released.
    Drop,
    /// The deep copy a `x.clone()` makes.
    Clone,
}

/// Which [`Op::Buf`] instruction (the names of real-time design §3.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufKind {
    /// `x = b[i]`.
    BufGet,
    /// `x = float(b[i])` of an `f32` buffer: the read and the widening in one.
    BufGetW,
    /// `b[i] = x`.
    BufSet,
    /// `b[i] = f32(x)` of an `f32` buffer and a `float` `x`: the narrowing and the store in one.
    BufSetN,
    /// `x = b.len()`.
    BufLen,
}

/// Which [`Op::Sync`] instruction (the methods of design 8.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncKind {
    /// `x = h.load()` (acquire).
    Load,
    /// `h.store(a)` (release).
    Store,
    /// `x = h.swap(a)`.
    Swap,
    /// `x = h.fetch_add(a)`, wrapping.
    FetchAdd,
    /// `x = h.compare_exchange(a, a + 1)`: whether it swapped.
    CompareExchange,
    /// `x = h.get(a)` of a `ParamValues`.
    ParamGet,
    /// `h.set(a, a + 1)` of a `ParamValues`.
    ParamSet,
    /// `x = h.len()` of a `ParamValues`.
    ParamLen,
    /// `x = h.try_push_from(a)` of a `Ring`: copies the scalar, or the fields of the object, in;
    /// `false` when the ring is full.
    RingPush,
    /// `x = h.try_pop_into(a)` of a `Ring` of a class: writes the oldest element into the
    /// object `a`; `false` when the ring is empty. A frozen object panics.
    RingPopInto,
    /// `x = h.try_pop_or(a)` of a `Ring` of scalars: the oldest element, or `a`.
    RingPopOr,
    /// `h.publish(a)` of a `BufferSlot`: hands the buffer `a` over (the main side). It gives no
    /// value: `x` is the handle's own register.
    SlotPublish,
    /// `x = h.collect()` of a `BufferSlot`: frees the buffers given back; how many (main side).
    SlotCollect,
    /// `x = h.latch()` of a `BufferSlot`: takes the newest published buffer; whether there was
    /// one (audio side).
    SlotLatch,
    /// `x = h.current()` of a `BufferSlot`: the latched buffer as a `Slice` (audio side).
    SlotCurrent,
    /// `x = h.swapped()` of a `BufferSlot`: whether the last latch installed a buffer.
    SlotSwapped,
}

/// What a [`Op::Pause`] waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseKind {
    /// Scheduler time: the operand is a number of seconds.
    Wait,
    /// Wall-clock time.
    WaitReal,
    /// The next `emit` of the `Signal` in the operand.
    WaitFor,
}

/// What an [`Op::Chan`] does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChanKind {
    /// `ch.send(v)`.
    Send,
    /// `ch.send(x.clone())`, written as `ch.send(x)` with the clone left out: the copy of the
    /// send is the copy `clone` would make, unless a user `impl Clone` could be called.
    SendClone,
    /// `ch.recv()`.
    Recv,
    /// `task.select(channels, timeout)`: the window holds the list and the timeout.
    Select,
}

/// What a [`Op::Join`] waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Join,
    JoinResult,
    JoinAll,
    /// `join` of a thread task (`Task[T]`), which waits for a worker thread.
    Task,
}

/// The offset operand of a jump, whichever width it has.
pub(crate) enum JumpSlot<'a> {
    Wide(&'a mut i32),
    Narrow(&'a mut i16),
}

impl Op {
    /// The relative offset of a jump instruction (from the instruction after it), `None` for every
    /// other. The one list of jumps: `FnCompiler::set_target` writes through it and
    /// [`Chunk::verify_control`](super::Chunk::verify_control) reads through it. It has no wildcard, so a new instruction
    /// cannot be added without saying whether it jumps.
    pub(crate) fn jump_slot(&mut self) -> Option<JumpSlot<'_>> {
        match self {
            Op::Jmp { off, .. }
            | Op::JmpIf { off, .. }
            | Op::JmpIfNot { off, .. }
            | Op::Loop { off, .. }
            | Op::SkipIfDead { off, .. } => Some(JumpSlot::Wide(off)),
            Op::JmpNotLtI { off, .. }
            | Op::JmpNotLeI { off, .. }
            | Op::JmpNotEqI { off, .. }
            | Op::JmpNotNeI { off, .. }
            | Op::JmpNotLtIK { off, .. }
            | Op::JmpNotLeIK { off, .. }
            | Op::JmpNotGtIK { off, .. }
            | Op::JmpNotGeIK { off, .. }
            | Op::JmpNotEqIK { off, .. }
            | Op::JmpNotNeIK { off, .. }
            | Op::ForRangeNext { off, .. }
            | Op::ForRangeNextIncl { off, .. } => Some(JumpSlot::Narrow(off)),
            Op::LoadUnit { .. }
            | Op::LoadBool { .. }
            | Op::LoadInt { .. }
            | Op::LoadK { .. }
            | Op::Copy { .. }
            | Op::Move { .. }
            | Op::Drop { .. }
            | Op::DropInert { .. }
            | Op::DropN { .. }
            | Op::Count { .. }
            | Op::StoreLocal { .. }
            | Op::NewCell { .. }
            | Op::CellGet { .. }
            | Op::CellSet { .. }
            | Op::UnwrapCell { .. }
            | Op::GetGlobal { .. }
            | Op::GetGlobalChecked { .. }
            | Op::CheckGlobal { .. }
            | Op::SetGlobal { .. }
            | Op::InitGlobal { .. }
            | Op::CallInit { .. }
            | Op::AddI { .. }
            | Op::SubI { .. }
            | Op::MulI { .. }
            | Op::DivI { .. }
            | Op::RemI { .. }
            | Op::AddIK { .. }
            | Op::MulIK { .. }
            | Op::DivIK { .. }
            | Op::RemIK { .. }
            | Op::EqIK { .. }
            | Op::NeIK { .. }
            | Op::NegI { .. }
            | Op::LtI { .. }
            | Op::LeI { .. }
            | Op::EqI { .. }
            | Op::NeI { .. }
            | Op::AddF { .. }
            | Op::SubF { .. }
            | Op::MulF { .. }
            | Op::DivF { .. }
            | Op::NegF { .. }
            | Op::LtF { .. }
            | Op::LeF { .. }
            | Op::EqF { .. }
            | Op::NeF { .. }
            | Op::Not { .. }
            | Op::Binary { .. }
            | Op::Site { .. }
            | Op::Unary { .. }
            | Op::Step { .. }
            | Op::Mark
            | Op::Breakpoint { .. }
            | Op::Call { .. }
            | Op::CallHidden { .. }
            | Op::CallValueIn { .. }
            | Op::CallHost { .. }
            | Op::CallValue { .. }
            | Op::CallBound { .. }
            | Op::CallDyn { .. }
            | Op::CallIfaceInout { .. }
            | Op::Rewrap { .. }
            | Op::CallOperator { .. }
            | Op::MakeClosure { .. }
            | Op::Return { .. }
            | Op::ReturnCopy { .. }
            | Op::ReturnUnit
            | Op::Print { .. }
            | Op::Show { .. }
            | Op::Format { .. }
            | Op::StrConcat { .. }
            | Op::Intrinsic { .. }
            | Op::Builtin { .. }
            | Op::ListPush { .. }
            | Op::ListLen { .. }
            | Op::StrLen { .. }
            | Op::ListPushMove { .. }
            | Op::StrStartsWith { .. }
            | Op::StrStartsWithK { .. }
            | Op::Coerce { .. }
            | Op::NewStruct { .. }
            | Op::NewObject { .. }
            | Op::NewVariant { .. }
            | Op::NewSomeObj { .. }
            | Op::NewTuple { .. }
            | Op::NewList { .. }
            | Op::NewMap { .. }
            | Op::MapInsert { .. }
            | Op::NewRange { .. }
            | Op::GetPath { .. }
            | Op::GetField { .. }
            | Op::ObjGet { .. }
            | Op::ToWeak { .. }
            | Op::FromWeak { .. }
            | Op::PlaceGet { .. }
            | Op::PlaceTake { .. }
            | Op::PlaceSet { .. }
            | Op::PlaceHold { .. }
            | Op::Unhold
            | Op::ListGetAt { .. }
            | Op::ListSetAt { .. }
            | Op::Buf { .. }
            | Op::Sync { .. }
            | Op::Math { .. }
            | Op::MapGetAt { .. }
            | Op::MapSetAt { .. }
            | Op::SetPath { .. }
            | Op::SetField { .. }
            | Op::FieldAddF { .. }
            | Op::FieldSubF { .. }
            | Op::FieldMulF { .. }
            | Op::FieldDivF { .. }
            | Op::FieldAddI { .. }
            | Op::FieldSubI { .. }
            | Op::FieldMulI { .. }
            | Op::AddFieldF { .. }
            | Op::SubFieldF { .. }
            | Op::MulFieldF { .. }
            | Op::DivFieldF { .. }
            | Op::FieldAddMulF { .. }
            | Op::FieldSubMulF { .. }
            | Op::CanonKey { .. }
            | Op::HoldIter { .. }
            | Op::HoldListPlace { .. }
            | Op::HoldListLend { .. }
            | Op::ForListNext { .. }
            | Op::ForListNextVar { .. }
            | Op::ForListNextLend { .. }
            | Op::ForMapNext { .. }
            | Op::ForSetNext { .. }
            | Op::ForIterNext { .. }
            | Op::ForWriteBack { .. }
            | Op::ForWriteBackLend { .. }
            | Op::TestVariant { .. }
            | Op::TestInt { .. }
            | Op::TestLit { .. }
            | Op::TestRange { .. }
            | Op::TestConst { .. }
            | Op::Unpack { .. }
            | Op::UnpackMove { .. }
            | Op::CheckHooks
            | Op::DropCheck { .. }
            | Op::FoldHooks
            | Op::Resume
            | Op::IterIsUser { .. }
            | Op::IterNextCall { .. }
            | Op::IterNextEnd { .. }
            | Op::Trap
            | Op::Unsupported { .. }
            | Op::SuspendReady
            | Op::Go { .. }
            | Op::Pause { .. }
            | Op::Join { .. }
            | Op::Chan { .. } => None,
        }
    }

    /// [`Op::jump_slot`], read.
    pub fn jump_offset(&self) -> Option<i64> {
        let mut copy = *self;
        match copy.jump_slot()? {
            JumpSlot::Wide(o) => Some(i64::from(*o)),
            JumpSlot::Narrow(o) => Some(i64::from(*o)),
        }
    }
}
