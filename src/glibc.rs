//! Newer glibc gave some functions new symbol versions (2.35 hypot, 2.38 fmod and the C23 strtol, 2.43 and 2.44
//! other math), so a build on a current distro would not start on one with glibc 2.34. build.rs sends every call
//! here (`--wrap`), and these call the original versions.
use std::{
    arch::global_asm,
    ffi::{c_char, c_int, c_long, c_longlong, c_ulonglong},
};

macro_rules! antigas {
    ($($envolve:ident $antiga:ident $nome:literal ($($arg:ident),+) $t:ty;)+) => {
        $(
            global_asm!(concat!(".symver ", stringify!($antiga), ",", $nome, "@GLIBC_2.2.5"));
            #[unsafe(no_mangle)]
            extern "C" fn $envolve($($arg: $t),+) -> $t {
                // SAFETY: the C signature of the math function, which takes any value.
                unsafe { $antiga($($arg),+) }
            }
        )+
        unsafe extern "C" { $(fn $antiga($($arg: $t),+) -> $t;)+ }
    };
}

antigas! {
    __wrap_atan2f antiga_atan2f "atan2f" (y, x) f32;
    __wrap_log10f antiga_log10f "log10f" (x) f32;
    __wrap_coshf antiga_coshf "coshf" (x) f32;
    __wrap_cosh antiga_cosh "cosh" (x) f64;
    __wrap_sinhf antiga_sinhf "sinhf" (x) f32;
    __wrap_sinh antiga_sinh "sinh" (x) f64;
    __wrap_acosf antiga_acosf "acosf" (x) f32;
    __wrap_asinf antiga_asinf "asinf" (x) f32;
    __wrap_acoshf antiga_acoshf "acoshf" (x) f32;
    __wrap_sqrtf antiga_sqrtf "sqrtf" (x) f32;
    __wrap_fmod antiga_fmod "fmod" (x, y) f64;
    __wrap_fmodf antiga_fmodf "fmodf" (x, y) f32;
    __wrap_hypot antiga_hypot "hypot" (x, y) f64;
    __wrap_hypotf antiga_hypotf "hypotf" (x, y) f32;
}

// Headers since glibc 2.38 turn strtol into __isoc23_strtol, which has no older version. The only difference is
// that C23 also reads "0b" as binary; the callers are PipeWire's inline helpers, whose numbers never use it.
macro_rules! sem_c23 {
    ($($envolve:ident $nome:ident $t:ty;)+) => {
        $(
            #[unsafe(no_mangle)]
            unsafe extern "C" fn $envolve(s: *const c_char, end: *mut *mut c_char, base: c_int) -> $t {
                // SAFETY: same contract as the function the C code asked for.
                unsafe { $nome(s, end, base) }
            }
        )+
        unsafe extern "C" { $(fn $nome(s: *const c_char, end: *mut *mut c_char, base: c_int) -> $t;)+ }
    };
}

sem_c23! {
    __wrap___isoc23_strtol strtol c_long;
    __wrap___isoc23_strtoll strtoll c_longlong;
    __wrap___isoc23_strtoull strtoull c_ulonglong;
}
