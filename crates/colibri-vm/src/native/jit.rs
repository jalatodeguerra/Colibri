//! The code loader: one Cranelift JIT module per generation of the program, with its code in an
//! arena of its own (one reservation, not one mapping per function).

use std::cell::RefCell;

use cranelift_codegen::Context;
use cranelift_frontend::FunctionBuilderContext;
#[cfg(not(any(windows, target_os = "macos")))]
use cranelift_jit::ArenaMemoryProvider;
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::Module;

use super::CODE_CAP;

/// The module and the reusable compiler state. Held by `Rc` from every chunk compiled into it
/// and from every running activation; the machine code is freed when the last holder goes.
pub(crate) struct JitHandle {
    pub module: RefCell<Option<JITModule>>,
    pub ctx: RefCell<Context>,
    pub fctx: RefCell<FunctionBuilderContext>,
    pub counter: std::cell::Cell<u32>,
}

impl JitHandle {
    /// A fresh module. May panic (an unsupported host, an arena that cannot be reserved): the
    /// caller catches that and turns native code off.
    pub(crate) fn new() -> Result<JitHandle, String> {
        let verify = if cfg!(debug_assertions) {
            "true"
        } else {
            "false"
        };
        let flags = [
            ("opt_level", "speed"),
            // A frame can be larger than a page (up to 256 registers, spills across helper calls):
            // probed inline, so that the stack grows through its guard page (Windows) as it should.
            ("enable_probestack", "true"),
            ("probestack_strategy", "inline"),
            // Kept so that external profilers can walk through native frames.
            ("preserve_frame_pointers", "true"),
            ("enable_verifier", verify),
        ];
        let mut builder = JITBuilder::with_flags(&flags, cranelift_module::default_libcall_names())
            .map_err(|e| e.to_string())?;
        // Windows commits what `ArenaMemoryProvider` reserves, so it gets an arena that commits
        // as it places code (`jit_win.rs`); macOS needs a `MAP_JIT` mapping for the hardened
        // runtime (`jit_mac.rs`; `new` fails, and the tier is off, where the process may not have
        // one); everywhere else reserving costs nothing.
        #[cfg(not(any(windows, target_os = "macos")))]
        let arena = ArenaMemoryProvider::new_with_size(CODE_CAP).map_err(|e| e.to_string())?;
        #[cfg(windows)]
        let arena = super::jit_win::WinArena::new(CODE_CAP).map_err(|e| e.to_string())?;
        #[cfg(target_os = "macos")]
        let arena = super::jit_mac::MacArena::new(CODE_CAP).map_err(|e| e.to_string())?;
        builder.memory_provider(Box::new(arena));
        let module = JITModule::new(builder);
        let ctx = module.make_context();
        Ok(JitHandle {
            module: RefCell::new(Some(module)),
            ctx: RefCell::new(ctx),
            fctx: RefCell::new(FunctionBuilderContext::new()),
            counter: std::cell::Cell::new(0),
        })
    }
}

impl Drop for JitHandle {
    fn drop(&mut self) {
        if let Some(module) = self.module.get_mut().take() {
            // SAFETY: the handle is held by every `NativeCode` and every `LeafCode` of the module
            // (`_jit`), and they by everything that runs them: an activation (`run_native` and
            // `rt_call` keep an `Rc<NativeCode>`), a callee entered through the scalar entry (its
            // chunk's `native.code`, never replaced while an activation is live), a leaf loop
            // (`leaf_lower::run` keeps an `Rc<LeafCode>`). So when it drops no function of the
            // module is running. The addresses kept elsewhere (the machine's table of scalar
            // entries, and the call sites' copies of it, which are in this module's own
            // `NativeCode`s) are forgotten by `new_generation` (with no activation live) when the
            // machine lets go of its handle, and a copy is only used with a current stamp.
            unsafe { module.free_memory() };
        }
    }
}

/// Where `size` bytes aligned to `align` go in a region of `len` bytes of which `used` are taken:
/// the offset, or `None` when they do not fit, when `align` is 0 or when a sum would overflow. The
/// code arenas of macOS and Windows place code with it, so that an offset they hand out is always
/// inside the mapping they own, whatever a caller asks for.
#[cfg(any(windows, target_os = "macos", test))]
pub(super) fn fit(used: usize, len: usize, size: usize, align: usize) -> Option<usize> {
    let at = used.checked_next_multiple_of(align)?;
    (at.checked_add(size)? <= len).then_some(at)
}

/// Held while code is defined and finalized in a module (`define_function` to
/// `finalize_definitions`): on Apple silicon the thread may write the code arena only inside it
/// (`jit_mac.rs`), and is executable again, on every path, when it ends. Nothing elsewhere.
#[must_use]
pub(crate) struct WriteScope {
    #[cfg(target_os = "macos")]
    _mac: super::jit_mac::WriteScope,
}

impl WriteScope {
    pub(crate) fn new() -> WriteScope {
        WriteScope {
            #[cfg(target_os = "macos")]
            _mac: super::jit_mac::WriteScope::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fit;

    /// `fit` is what keeps an arena's pointers inside its mapping (the macOS and Windows arenas
    /// use it): aligned, inside `len`, and `None` for a request that overflows or has no alignment,
    /// where plain arithmetic would wrap to an offset in range.
    #[test]
    fn a_placement_is_aligned_inside_the_region_and_never_wraps() {
        assert_eq!(fit(0, 64, 64, 1), Some(0));
        assert_eq!(fit(0, 64, 65, 1), None);
        assert_eq!(fit(1, 64, 8, 16), Some(16));
        assert_eq!(fit(1, 64, 48, 16), Some(16));
        assert_eq!(fit(1, 64, 49, 16), None, "the alignment is paid for");
        assert_eq!(fit(64, 64, 0, 1), Some(64), "an empty request at the end");
        assert_eq!(fit(64, 64, 1, 1), None);
        assert_eq!(fit(0, 64, 8, 0), None, "no alignment");
        assert_eq!(
            fit(1, usize::MAX, 8, usize::MAX),
            None,
            "the round-up overflows"
        );
        assert_eq!(fit(8, 64, usize::MAX, 8), None, "the end overflows");
        assert_eq!(fit(usize::MAX - 4, usize::MAX, 8, 1), None);
    }
}
