use super::{
    F2Ieq, LEnum, LTnum, OP_CALL, OP_RETURN, floatforloop, lessequalothers, lessthanothers,
    luaV_concat, luaV_equalobj, luaV_finishget, luaV_finishset, luaV_idiv, luaV_mod, luaV_modf,
    luaV_objlen, luaV_shiftl, luaV_tointegerns, pushclosure,
};
use crate::ldo::{
    call_fp, luaD_call, luaD_poscall, luaD_precall, luaD_pretailcall, setup_lua_ci,
    setup_tailcall_ci,
};
use crate::lfunc::{luaF_close, luaF_closeupval, luaF_newtbcupval};
use crate::lobject::Proto;
use crate::lstate::CallInfo;
use crate::ltm::{
    TM_BNOT, TM_LE, TM_LT, TM_UNM, TMS, luaT_adjustvarargs, luaT_callorderiTM, luaT_getvarargs,
    luaT_trybinTM, luaT_trybinassocTM, luaT_trybiniTM,
};
use crate::value::UnsafeValue;
use crate::{
    ArithError, Float, LuaFn, NON_YIELDABLE_WAKER, StackValue, Str, Table, Thread, UserData,
    luaH_get, luaH_getint, luaH_getshortstr, luaH_getstr, luaH_realasize, luaH_resize,
    luaH_resizearray,
};
use alloc::boxed::Box;
use core::any::Any;
use core::hint::unreachable_unchecked;
use core::mem::{DropGuard, ManuallyDrop, transmute};
use core::pin::{Pin, pin};
use core::ptr::{null, null_mut};
use core::task::{Poll, Waker};
use libm::{floor, pow};

type c_int = i32;
type c_uint = u32;

pub async unsafe fn run<A>(
    td: *const Thread<A>,
    mut ci: *mut CallInfo,
) -> Result<(), Box<dyn core::error::Error>> {
    let td = &*td;

    'top: loop {
        let stack = td.stack.get();
        let f = unsafe { stack.add((*ci).func) };
        let f = unsafe { &*(*f).value_.gc.cast::<LuaFn<A>>() };
        let p = f.p.get();
        let pc = unsafe { (*ci).pc };
        let mut pc = (*p).code.add(pc).cast_const();
        let mut cx = Context {
            td,
            ci,
            f,
            p,
            k: (*p).k,
            base: unsafe { stack.add((*ci).func + 1) },
        };

        loop {
            let base = cx.base;
            let s = unsafe { dispatch(&mut cx, base, pc, 0) };
            let next = match s.into_result() {
                Ok(Pc::Handled(v)) => {
                    pc = v;
                    continue;
                }
                Ok(Pc::Unhandled(v)) => v,
                Err(e) => return Err(e),
            };

            #[cfg(not(unstable_feature))]
            core::hint::cold_path();

            // Execute unhandled instruction.
            let i = next.sub(1).read();
            let mut base = cx.base;

            pc = next;

            match i & 0x7F {
                OP_CALL => {
                    let ra = base.offset((i >> 7 & !(!(0u32) << 8)) as isize);
                    let args = (i >> 7 + 8 + 1 & !(!(0u32) << 8)) as i32;
                    let nresults = (i >> 7 + 8 + 1 + 8 & !(!(0u32) << 8)) as i32 - 1;

                    if args != 0 {
                        td.top.set(ra.offset(args as isize));
                    }

                    cx.set_pc(pc);

                    // Call.
                    let newci = match luaD_precall(td, ra, nresults).await {
                        Ok(v) => v,
                        Err(e) => return Err(e),
                    };

                    if !newci.is_null() {
                        ci = newci;
                        continue 'top;
                    }

                    cx.load_base();
                }
                OP_RETURN => {
                    let mut ra = base.offset((i >> 7 & !(!(0u32) << 8)) as isize);
                    let mut n: c_int = (i >> 7 + 8 + 1 & !(!(0u32) << 8)) as i32 - 1;
                    let nparams1 = (i >> 7 + 8 + 1 + 8 & !(!(0u32) << 8)) as i32;

                    if n < 0 {
                        n = td.top.get().offset_from(ra) as i32;
                    }

                    cx.set_pc(pc);

                    if (i & 1 << 7 + 8) != 0 {
                        let top = td.stack.get().add((*ci).top.get());

                        (*ci).u2.nres = n;

                        if td.top.get() < top {
                            td.top.set(top);
                        }

                        if let Err(e) = luaF_close(td, base) {
                            return Err(e); // Requires unsized coercion.
                        }

                        base = td.stack.get().add((*ci).func + 1);
                        ra = base.offset((i >> 7 & !(!(0u32) << 8)) as isize);
                    }

                    if nparams1 != 0 {
                        (*ci).func = (*ci)
                            .func
                            .strict_sub_signed(((*ci).nextraargs + nparams1) as isize);
                    }

                    td.top.set(ra.offset(n as isize));

                    if let Err(e) = luaD_poscall(td, ci, n) {
                        return Err(e);
                    }

                    break;
                }
                v => todo!("op {v}"),
            }
        }

        if (*ci).callstatus & 1 << 2 != 0 {
            return Ok(());
        }

        ci = (*ci).previous;
    }
}

#[cfg(unstable_feature)]
macro_rules! exec {
    ($expr:expr) => {
        become $expr
    };
}

#[cfg(not(unstable_feature))]
macro_rules! exec {
    ($expr:expr) => {
        $expr
    };
}

#[inline(always)]
unsafe fn dispatch<A>(
    cx: &mut Context<A>,
    base: *mut StackValue<A>,
    mut pc: *const u32,
    _: u32,
) -> Status {
    // Read next instruction.
    let i = pc.read();
    let t = &[
        move_::<A>, // OP_MOVE
        loadi,      // OP_LOADI
        loadf,      // OP_LOADF
        unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled,
        unhandled, unhandled, unhandled, unhandled, unhandled, settable, // OP_SETTABLE
        unhandled, unhandled, newtable, // OP_NEWTABLE
        unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled,
        unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled,
        unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled,
        unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled,
        unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled,
        unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled,
        unhandled, // OP_CALL
        unhandled, unhandled, // OP_RETURN
        unhandled, unhandled, forloop, // OP_FORLOOP
        forprep, // OP_FORPREP
        unhandled, unhandled, unhandled, unhandled, closure, // OP_CLOSURE
        unhandled, varargprep, // OP_VARARGPREP
        unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled,
        unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled,
        unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled,
        unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled,
        unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled, unhandled,
        unhandled, unhandled, unhandled, unhandled, unhandled, unhandled,
    ];

    pc = pc.add(1);

    // Dispatch.
    let f = t[(i & 0x7F) as usize];

    exec!(f(cx, base, pc, i))
}

#[cfg(unstable_feature)]
macro_rules! next {
    ($cx:ident, $base:ident, $pc:ident, $i:ident) => {
        dispatch($cx, $base, $pc, $i)
    };
}

#[cfg(not(unstable_feature))]
macro_rules! next {
    ($cx:ident, $base:ident, $pc:ident, $i:ident) => {
        Status::handled($pc)
    };
}

unsafe fn move_<A>(
    cx: &mut Context<A>,
    base: *mut StackValue<A>,
    pc: *const u32,
    i: u32,
) -> Status {
    let ra = base.add((i >> 7 & 0xFF) as usize);
    let rb = base.add((i >> 7 + 8 + 1 & 0xFF) as usize);

    (*ra).tt_ = (*rb).tt_;
    (*ra).value_ = (*rb).value_;

    next!(cx, base, pc, i)
}

unsafe fn loadi<A>(
    cx: &mut Context<A>,
    base: *mut StackValue<A>,
    pc: *const u32,
    i: u32,
) -> Status {
    let ra = base.add((i >> 7 & 0xFF) as usize);
    let b: i64 = ((i >> 15 & 0x1FFFF) as i32 - ((1 << 17) - 1 >> 1)) as i64;

    (*ra).tt_ = 3 | 0 << 4;
    (*ra).value_.i = b;

    next!(cx, base, pc, i)
}

unsafe fn loadf<A>(
    cx: &mut Context<A>,
    base: *mut StackValue<A>,
    pc: *const u32,
    i: u32,
) -> Status {
    let ra = base.add((i >> 7 & 0xFF) as usize);
    let b = (i >> 7 + 8 & !(!(0u32) << 8 + 8 + 1)) as i32 - ((1 << 8 + 8 + 1) - 1 >> 1);

    (*ra).tt_ = 3 | 1 << 4;
    (*ra).value_.n = (b as f64).into();

    next!(cx, base, pc, i)
}

unsafe fn settable<A>(
    cx: &mut Context<A>,
    mut base: *mut StackValue<A>,
    pc: *const u32,
    i: u32,
) -> Status {
    let td = cx.td;
    let tab = base.offset((i >> 7 & !(!(0u32) << 8)) as isize);
    let key = base.offset((i >> 7 + 8 + 1 & !(!(0u32) << 8)) as isize);
    let val = (i >> 7 + 8 + 1 + 8 & !(!(0u32) << 8)) as isize;
    let val = if (i & 1 << 7 + 8) != 0 {
        cx.k.offset(val)
    } else {
        base.offset(val).cast()
    };

    // Check if table.
    let slot = match (*tab).tt_ == 5 | 0 << 4 | 1 << 6 {
        true => luaH_get((*tab).value_.gc.cast(), key.cast()),
        false => null(),
    };

    if !slot.is_null() && (*slot).tt_ & 0xf != 0 {
        let slot = slot.cast_mut();

        (*slot).tt_ = (*val).tt_;
        (*slot).value_ = (*val).value_;

        if (*val).tt_ & 1 << 6 != 0 && (*(*tab).value_.gc).marked.get() & 1 << 5 != 0 {
            if (*(*val).value_.gc).marked.is_white() {
                (*td).hdr.global().gc.barrier_back((*tab).value_.gc);
            }
        }
    } else {
        let ci = cx.ci;

        (*td).top.set(td.stack.get().add((*ci).top.get()));

        cx.set_pc(pc);

        if let Err(e) = luaV_finishset(td, tab.cast(), key.cast(), val, slot) {
            return Status::error(e);
        }

        base = cx.load_base();
    }

    next!(cx, base, pc, i)
}

unsafe fn newtable<A>(
    cx: &mut Context<A>,
    base: *mut StackValue<A>,
    mut pc: *const u32,
    i: u32,
) -> Status {
    let td = cx.td;
    let ra = base.offset((i >> 7 & !(!(0u32) << 8)) as isize);
    let mut b = (i >> 7 + 8 + 1 & !(!(0u32) << 8)) as i32;
    let mut c = (i >> 7 + 8 + 1 + 8 & !(!(0u32) << 8)) as i32;

    if b > 0 {
        b = 1 << b - 1;
    }

    if (i & 1 << 7 + 8) != 0 {
        let i = pc.read();

        c += (i >> 7 & !(!(0u32) << 8 + 8 + 1 + 8)) as i32 * ((1 << 8) - 1 + 1);
    }

    pc = pc.add(1);

    td.top.set(ra.offset(1));

    // Create table.
    let t = Table::new(td.hdr.global);

    (*ra).tt_ = 5 | 0 << 4 | 1 << 6;
    (*ra).value_.gc = t.cast();

    if b != 0 || c != 0 {
        luaH_resize(t, c.cast_unsigned(), b.cast_unsigned());
    }

    td.top.set(ra.offset(1));
    td.hdr.global().gc.step();

    // Load new base.
    let base = cx.load_base();

    next!(cx, base, pc, i)
}

unsafe fn forloop<A>(
    cx: &mut Context<A>,
    base: *mut StackValue<A>,
    mut pc: *const u32,
    i: u32,
) -> Status {
    let ra = base.offset((i >> 7 & !(!(0u32) << 8)) as isize);
    let step = ra.offset(2);

    if (*step).tt_ == 3 | 0 << 4 {
        let rem = ra.offset(1);
        let v = (*rem).value_.i.cast_unsigned();

        if v != 0 {
            (*rem).value_.i = v.wrapping_sub(1).cast_signed();

            // Update internal index.
            let idx = (*ra)
                .value_
                .i
                .cast_unsigned()
                .wrapping_add((*step).value_.i.cast_unsigned())
                .cast_signed();

            (*ra).value_.i = idx;

            // Update control variable.
            let ctl = ra.offset(3);

            (*ctl).tt_ = 3 | 0 << 4;
            (*ctl).value_.i = idx;

            pc = pc.offset(-((i >> 7 + 8 & !(!(0u32) << 8 + 8 + 1)) as isize));
        }
    } else if floatforloop(ra) {
        pc = pc.offset(-((i >> 7 + 8 & !(!(0u32) << 8 + 8 + 1)) as isize));
    }

    next!(cx, base, pc, i)
}

unsafe fn forprep<A>(
    cx: &mut Context<A>,
    base: *mut StackValue<A>,
    mut pc: *const u32,
    i: u32,
) -> Status {
    let td = cx.td;
    let ci = cx.ci;
    let ra = base.offset((i >> 7 & !(!(0u32) << 8)) as isize);

    td.top.set(td.stack.get().add((*ci).top.get()));
    cx.set_pc(pc);

    match super::forprep(td, ra) {
        Ok(true) => pc = pc.offset(((i >> 7 + 8 & !(!(0u32) << 8 + 8 + 1)) as i32 + 1) as isize),
        Ok(false) => (),
        Err(e) => return Status::error(e),
    }

    next!(cx, base, pc, i)
}

unsafe fn closure<A>(
    cx: &mut Context<A>,
    base: *mut StackValue<A>,
    pc: *const u32,
    i: u32,
) -> Status {
    let td = cx.td;
    let ci = cx.ci;
    let f = cx.f;
    let p = cx.p;
    let ra = base.offset((i >> 7 & !(!(0u32) << 8)) as isize);
    let p = *((*p).p).offset((i >> 7 + 8 & !(!(0u32) << 8 + 8 + 1)) as isize);

    (*td).top.set(td.stack.get().add((*ci).top.get()));

    pushclosure(td, p, &f.upvals, base, ra);

    (*td).top.set(ra.offset(1));
    (*td).hdr.global().gc.step();

    // Load new base.
    let base = cx.load_base();

    next!(cx, base, pc, i)
}

unsafe fn varargprep<A>(
    cx: &mut Context<A>,
    _: *mut StackValue<A>,
    pc: *const u32,
    i: u32,
) -> Status {
    let td = cx.td;
    let ci = cx.ci;
    let p = cx.p;

    cx.set_pc(pc);

    if let Err(e) = luaT_adjustvarargs(td, (i >> 7 & !(!(0u32) << 8)) as c_int, ci, p) {
        return Status::error(e);
    }

    // Load new base.
    let base = cx.load_base();

    next!(cx, base, pc, i)
}

unsafe fn unhandled<A>(
    _: &mut Context<A>,
    _: *mut StackValue<A>,
    pc: *const u32,
    _: u32,
) -> Status {
    Status::unhandled(pc)
}

/// Context to dispatch instruction.
struct Context<'a, A> {
    td: &'a Thread<A>,
    ci: *mut CallInfo,
    f: &'a LuaFn<A>,
    p: *const Proto<A>,
    k: *const UnsafeValue<A>,
    base: *mut StackValue<A>,
}

impl<'a, A> Context<'a, A> {
    #[inline(always)]
    unsafe fn set_pc(&self, pc: *const u32) {
        (*self.ci).pc = pc.offset_from_unsigned((*self.p).code);
    }

    #[inline(always)]
    unsafe fn load_base(&mut self) -> *mut StackValue<A> {
        self.base = (*self.td).stack.get().add((*self.ci).func + 1);
        self.base
    }
}

/// Instruction dispatch status.
#[repr(transparent)]
struct Status(*mut [u8]); // We use slice to force return on registers.

impl Status {
    #[inline(always)]
    fn handled(pc: *const u32) -> Self {
        Self(core::ptr::slice_from_raw_parts_mut(pc.cast_mut().cast(), 0))
    }

    #[inline(always)]
    fn unhandled(pc: *const u32) -> Self {
        Self(core::ptr::slice_from_raw_parts_mut(null_mut(), pc.addr()))
    }

    #[inline]
    fn error(e: Box<dyn core::error::Error>) -> Self {
        Self(unsafe { transmute(Box::into_raw(e)) })
    }

    #[inline(always)]
    fn into_result(self) -> Result<Pc, Box<dyn core::error::Error>> {
        let s = ManuallyDrop::new(self);
        let p = s.0 as *mut u8;
        let l = s.0.len();

        if p.is_null() {
            Ok(Pc::Unhandled(l as _))
        } else if l == 0 {
            Ok(Pc::Handled(p.cast()))
        } else {
            let e = unsafe { transmute::<_, *mut dyn core::error::Error>(s.0) };

            Err(unsafe { Box::from_raw(e) })
        }
    }
}

impl Drop for Status {
    fn drop(&mut self) {
        if !self.0.is_null() && !self.0.is_empty() {
            let e = unsafe { transmute::<_, *mut dyn core::error::Error>(self.0) };

            drop(unsafe { Box::from_raw(e) });
        }
    }
}

/// Encapsulates PC returned from dispatch function.
#[derive(Clone, Copy)]
enum Pc {
    Handled(*const u32),
    Unhandled(*const u32),
}
