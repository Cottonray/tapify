//! A thin wrapper over the raw JNI function table (`jni-sys`).
//!
//! Every call checks for a pending Java exception and turns it into `Err(String)` with the
//! exception's `toString()`, so callers can use `?` and never leave an exception pending.

use jni_sys::{
    jclass, jfieldID, jint, jlong, jmethodID, jobject, jsize, jstring, jvalue, JNIEnv,
    JNINativeInterface__1_6,
};
use std::ffi::CString;

pub type JResult<T> = Result<T, String>;

#[derive(Clone, Copy)]
pub struct Env {
    raw: *mut JNIEnv,
}

/// A local reference. Freed in bulk by [`Env::frame`]; the agent never stores one.
pub type Obj = jobject;

impl Env {
    /// # Safety
    /// `raw` must be the `JNIEnv` of the current thread.
    pub unsafe fn from_raw(raw: *mut JNIEnv) -> Self {
        Self { raw }
    }

    fn t(&self) -> &JNINativeInterface__1_6 {
        // SAFETY: Android's runtime implements JNI 1.6 and newer.
        unsafe { &(**self.raw).v1_6 }
    }

    /// Turn a pending Java exception into an error message.
    fn check(&self) -> JResult<()> {
        unsafe {
            if !(self.t().ExceptionCheck)(self.raw) {
                return Ok(());
            }
            let ex = (self.t().ExceptionOccurred)(self.raw);
            (self.t().ExceptionClear)(self.raw);
            let msg = self.describe(ex).unwrap_or_else(|_| "Java exception".into());
            (self.t().DeleteLocalRef)(self.raw, ex);
            Err(msg)
        }
    }

    fn describe(&self, obj: Obj) -> JResult<String> {
        let cls = self.class("java/lang/Object")?;
        let to_string = self.method(cls, "toString", "()Ljava/lang/String;")?;
        let s = unsafe { (self.t().CallObjectMethodA)(self.raw, obj, to_string, std::ptr::null()) };
        unsafe { (self.t().ExceptionClear)(self.raw) };
        self.string(s).map(|s| s.unwrap_or_default())
    }

    /// Run `f` inside a local reference frame, so references made while walking a tree of
    /// hundreds of nodes do not pile up in a native method that never returns.
    pub fn frame<T>(&self, capacity: jint, f: impl FnOnce() -> T) -> T {
        unsafe { (self.t().PushLocalFrame)(self.raw, capacity) };
        let out = f();
        unsafe { (self.t().PopLocalFrame)(self.raw, std::ptr::null_mut()) };
        out
    }

    pub fn global(&self, obj: Obj) -> Obj {
        unsafe { (self.t().NewGlobalRef)(self.raw, obj) }
    }

    pub fn class(&self, name: &str) -> JResult<jclass> {
        let c = CString::new(name).unwrap();
        let cls = unsafe { (self.t().FindClass)(self.raw, c.as_ptr()) };
        self.check().map_err(|e| format!("{name}: {e}"))?;
        Ok(cls)
    }

    pub fn method(&self, cls: jclass, name: &str, sig: &str) -> JResult<jmethodID> {
        let (n, s) = (CString::new(name).unwrap(), CString::new(sig).unwrap());
        let id = unsafe { (self.t().GetMethodID)(self.raw, cls, n.as_ptr(), s.as_ptr()) };
        self.check().map_err(|e| format!("{name}{sig}: {e}"))?;
        Ok(id)
    }

    pub fn static_method(&self, cls: jclass, name: &str, sig: &str) -> JResult<jmethodID> {
        let (n, s) = (CString::new(name).unwrap(), CString::new(sig).unwrap());
        let id = unsafe { (self.t().GetStaticMethodID)(self.raw, cls, n.as_ptr(), s.as_ptr()) };
        self.check().map_err(|e| format!("{name}{sig}: {e}"))?;
        Ok(id)
    }

    pub fn field(&self, cls: jclass, name: &str, sig: &str) -> JResult<jfieldID> {
        let (n, s) = (CString::new(name).unwrap(), CString::new(sig).unwrap());
        let id = unsafe { (self.t().GetFieldID)(self.raw, cls, n.as_ptr(), s.as_ptr()) };
        self.check().map_err(|e| format!("{name}: {e}"))?;
        Ok(id)
    }

    pub fn new_object(&self, cls: jclass, ctor: jmethodID, args: &[jvalue]) -> JResult<Obj> {
        let o = unsafe { (self.t().NewObjectA)(self.raw, cls, ctor, args.as_ptr()) };
        self.check()?;
        Ok(o)
    }

    pub fn obj(&self, o: Obj, m: jmethodID, args: &[jvalue]) -> JResult<Obj> {
        let r = unsafe { (self.t().CallObjectMethodA)(self.raw, o, m, args.as_ptr()) };
        self.check()?;
        Ok(r)
    }

    pub fn int(&self, o: Obj, m: jmethodID, args: &[jvalue]) -> JResult<jint> {
        let r = unsafe { (self.t().CallIntMethodA)(self.raw, o, m, args.as_ptr()) };
        self.check()?;
        Ok(r)
    }

    pub fn bool(&self, o: Obj, m: jmethodID, args: &[jvalue]) -> JResult<bool> {
        let r = unsafe { (self.t().CallBooleanMethodA)(self.raw, o, m, args.as_ptr()) };
        self.check()?;
        Ok(r)
    }

    pub fn void(&self, o: Obj, m: jmethodID, args: &[jvalue]) -> JResult<()> {
        unsafe { (self.t().CallVoidMethodA)(self.raw, o, m, args.as_ptr()) };
        self.check()
    }

    pub fn static_obj(&self, cls: jclass, m: jmethodID, args: &[jvalue]) -> JResult<Obj> {
        let r = unsafe { (self.t().CallStaticObjectMethodA)(self.raw, cls, m, args.as_ptr()) };
        self.check()?;
        Ok(r)
    }

    pub fn static_void(&self, cls: jclass, m: jmethodID, args: &[jvalue]) -> JResult<()> {
        unsafe { (self.t().CallStaticVoidMethodA)(self.raw, cls, m, args.as_ptr()) };
        self.check()
    }

    pub fn static_long(&self, cls: jclass, m: jmethodID, args: &[jvalue]) -> JResult<jlong> {
        let r = unsafe { (self.t().CallStaticLongMethodA)(self.raw, cls, m, args.as_ptr()) };
        self.check()?;
        Ok(r)
    }

    pub fn get_int(&self, o: Obj, f: jfieldID) -> jint {
        unsafe { (self.t().GetIntField)(self.raw, o, f) }
    }

    pub fn set_int(&self, o: Obj, f: jfieldID, v: jint) {
        unsafe { (self.t().SetIntField)(self.raw, o, f, v) }
    }

    pub fn is_null(o: Obj) -> bool {
        o.is_null()
    }

    /// A Java string as UTF-16, so Hangul and emoji survive (the "UTF" JNI calls use
    /// modified UTF-8, which breaks characters outside the BMP).
    pub fn string(&self, s: jstring) -> JResult<Option<String>> {
        if s.is_null() {
            return Ok(None);
        }
        let len = unsafe { (self.t().GetStringLength)(self.raw, s) };
        let mut buf = vec![0u16; len as usize];
        unsafe { (self.t().GetStringRegion)(self.raw, s, 0, len, buf.as_mut_ptr()) };
        self.check()?;
        Ok(Some(String::from_utf16_lossy(&buf)))
    }

    pub fn new_string(&self, s: &str) -> JResult<jstring> {
        let units: Vec<u16> = s.encode_utf16().collect();
        let r = unsafe { (self.t().NewString)(self.raw, units.as_ptr(), units.len() as jsize) };
        self.check()?;
        Ok(r)
    }

    pub fn array_len(&self, a: Obj) -> jsize {
        unsafe { (self.t().GetArrayLength)(self.raw, a) }
    }

    pub fn array_get(&self, a: Obj, i: jsize) -> JResult<Obj> {
        let r = unsafe { (self.t().GetObjectArrayElement)(self.raw, a, i) };
        self.check()?;
        Ok(r)
    }
}

pub fn v_obj(o: Obj) -> jvalue {
    jvalue { l: o }
}
pub fn v_int(i: jint) -> jvalue {
    jvalue { i }
}
pub fn v_long(j: jlong) -> jvalue {
    jvalue { j }
}
pub fn v_float(f: f32) -> jvalue {
    jvalue { f }
}
pub fn v_bool(z: bool) -> jvalue {
    jvalue { z }
}
