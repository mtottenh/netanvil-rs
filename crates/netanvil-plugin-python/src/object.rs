//! The part of Python's C API that is needed, with references that are counted.

use std::ffi::{c_char, CStr};
use std::marker::PhantomData;
use std::ptr::{null, null_mut, NonNull};

use netanvil_plugin::error::{shorten, PluginError, Result};
use pyo3_ffi::*;

/// A reference to an object of the interpreter that this thread runs.
///
/// Not `Send`, and nobody gets one without a [`Python`], so it is only used
/// where its interpreter is. But it must not be dropped after the end of the
/// call it was made in, unless the interpreter has been entered again.
pub(crate) struct Object(NonNull<PyObject>);

impl Object {
    /// Take over a reference. `None` if there is none, after an exception.
    ///
    /// # Safety
    /// As for the function of the C API that has returned it.
    unsafe fn owned(object: *mut PyObject) -> Option<Self> {
        NonNull::new(object).map(Self)
    }

    /// Add a reference to one that belongs to something else.
    ///
    /// # Safety
    /// The object still exists, or this is null.
    unsafe fn borrowed(object: *mut PyObject) -> Option<Self> {
        unsafe {
            Py_XINCREF(object);
            Self::owned(object)
        }
    }

    pub(crate) fn as_ptr(&self) -> *mut PyObject {
        self.0.as_ptr()
    }

    pub(crate) fn is_none(&self) -> bool {
        unsafe { Py_IsNone(self.as_ptr()) != 0 }
    }

    pub(crate) fn is_callable(&self) -> bool {
        unsafe { PyCallable_Check(self.as_ptr()) != 0 }
    }

    /// Such as `int`.
    pub(crate) fn type_name(&self) -> String {
        // SAFETY: every type has a name that ends with a zero.
        let name = unsafe { CStr::from_ptr((*Py_TYPE(self.as_ptr())).tp_name) };
        name.to_string_lossy().into_owned()
    }

    pub(crate) fn as_bool(&self) -> Option<bool> {
        unsafe {
            let is_bool = PyBool_Check(self.as_ptr()) != 0;
            is_bool.then(|| Py_IsTrue(self.as_ptr()) != 0)
        }
    }

    /// The content of `bytes` or a `bytearray`.
    pub(crate) fn as_bytes(&self) -> Option<&[u8]> {
        let object = self.as_ptr();
        // SAFETY: no script runs while the content is borrowed.
        unsafe {
            let (data, length) = if PyBytes_Check(object) != 0 {
                (PyBytes_AsString(object), PyBytes_Size(object))
            } else if PyByteArray_Check(object) != 0 {
                (PyByteArray_AsString(object), PyByteArray_Size(object))
            } else {
                return None;
            };
            Some(std::slice::from_raw_parts(data.cast(), length as usize))
        }
    }

    pub(crate) fn is_dict(&self) -> bool {
        unsafe { PyDict_Check(self.as_ptr()) != 0 }
    }

    /// The number of entries of a dict.
    pub(crate) fn dict_len(&self) -> usize {
        debug_assert!(self.is_dict());
        unsafe { PyDict_Size(self.as_ptr()) as usize }
    }

    /// The entries of a dict. `f` must not run any code of the script.
    pub(crate) fn for_each_entry(
        &self,
        mut f: impl FnMut(Object, Object) -> Result<()>,
    ) -> Result<()> {
        debug_assert!(self.is_dict());
        let (mut position, mut key, mut value) = (0, null_mut(), null_mut());
        unsafe {
            while PyDict_Next(self.as_ptr(), &mut position, &mut key, &mut value) != 0 {
                let entry = (Self::borrowed(key), Self::borrowed(value));
                let (Some(key), Some(value)) = entry else {
                    unreachable!("an entry has a key and a value");
                };
                f(key, value)?;
            }
        }
        Ok(())
    }

    /// The length of a list or tuple, `None` for everything else.
    pub(crate) fn sequence_len(&self) -> Option<usize> {
        let object = self.as_ptr();
        unsafe {
            if PyList_Check(object) != 0 {
                Some(PyList_Size(object) as usize)
            } else if PyTuple_Check(object) != 0 {
                Some(PyTuple_Size(object) as usize)
            } else {
                None
            }
        }
    }

    /// An item of a list or tuple. `None` behind its end.
    pub(crate) fn item(&self, index: usize) -> Option<Object> {
        if index >= self.sequence_len()? {
            return None;
        }
        let (object, index) = (self.as_ptr(), index as Py_ssize_t);
        unsafe {
            Self::borrowed(if PyList_Check(object) != 0 {
                PyList_GetItem(object, index)
            } else {
                PyTuple_GetItem(object, index)
            })
        }
    }
}

impl Clone for Object {
    fn clone(&self) -> Self {
        // SAFETY: `self` keeps it alive.
        unsafe { Py_INCREF(self.as_ptr()) };
        Self(self.0)
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        // SAFETY: see the type.
        unsafe { Py_DECREF(self.as_ptr()) };
    }
}

/// Shows that this thread runs an interpreter.
#[derive(Clone, Copy)]
pub(crate) struct Python<'a> {
    /// The function of the prelude that turns an exception into text.
    describe: Option<&'a Object>,
    _not_send: PhantomData<*const ()>,
}

impl<'a> Python<'a> {
    /// # Safety
    /// This thread has to run an interpreter as long as the result is used.
    pub(crate) unsafe fn assume_running() -> Self {
        Self {
            describe: None,
            _not_send: PhantomData,
        }
    }

    pub(crate) fn with_describe<'b>(self, describe: &'b Object) -> Python<'b> {
        Python {
            describe: Some(describe),
            _not_send: PhantomData,
        }
    }

    /// The pending exception as an error of `call`.
    pub(crate) fn error(self, call: &str) -> PluginError {
        // SAFETY: a new reference, or null.
        let Some(raised) = (unsafe { Object::owned(PyErr_GetRaisedException()) }) else {
            return PluginError::Python(format!("{call}: failed"));
        };
        let description = self.describe.and_then(|describe| {
            let text = self.try_call(describe, &[&raised])?;
            self.try_text(&text)?.map(String::from)
        });
        // Such as when it has no memory for the text.
        unsafe { PyErr_Clear() };
        let description = description.unwrap_or_else(|| raised.type_name());
        PluginError::Python(shorten(format_args!("{call}: {description}")))
    }

    /// # Safety
    /// `object` is a new reference, or null with an exception.
    unsafe fn made(self, object: *mut PyObject) -> Result<Object> {
        unsafe { Object::owned(object) }.ok_or_else(|| self.error("passing a value to the plugin"))
    }

    pub(crate) fn none(self) -> Object {
        unsafe { Object::borrowed(Py_None()) }.expect("always there")
    }

    pub(crate) fn boolean(self, value: bool) -> Object {
        let object = unsafe {
            if value {
                Py_True()
            } else {
                Py_False()
            }
        };
        unsafe { Object::borrowed(object) }.expect("always there")
    }

    pub(crate) fn integer(self, value: u64) -> Result<Object> {
        unsafe { self.made(PyLong_FromUnsignedLongLong(value)) }
    }

    pub(crate) fn float(self, value: f64) -> Result<Object> {
        unsafe { self.made(PyFloat_FromDouble(value)) }
    }

    pub(crate) fn string(self, text: &str) -> Result<Object> {
        let (data, length) = (text.as_ptr().cast(), text.len() as Py_ssize_t);
        unsafe { self.made(PyUnicode_FromStringAndSize(data, length)) }
    }

    /// A string as the names in a script are, which makes looking it up in a
    /// dict a comparison of addresses.
    pub(crate) fn name(self, text: &str) -> Result<Object> {
        let mut name = self.string(text)?.into_ptr();
        unsafe {
            PyUnicode_InternInPlace(&mut name);
            self.made(name)
        }
    }

    pub(crate) fn bytes(self, bytes: &[u8]) -> Result<Object> {
        let (data, length) = (bytes.as_ptr().cast(), bytes.len() as Py_ssize_t);
        unsafe { self.made(PyBytes_FromStringAndSize(data, length)) }
    }

    pub(crate) fn strings(self, items: &[String]) -> Result<Object> {
        unsafe {
            let list = self.made(PyList_New(0))?;
            for item in items {
                let item = self.string(item)?;
                if PyList_Append(list.as_ptr(), item.as_ptr()) != 0 {
                    return Err(self.error("passing a list to the plugin"));
                }
            }
            Ok(list)
        }
    }

    pub(crate) fn dict(self) -> Result<Object> {
        unsafe { self.made(PyDict_New()) }
    }

    pub(crate) fn set(self, dict: &Object, key: &Object, value: &Object) -> Result<()> {
        match unsafe { PyDict_SetItem(dict.as_ptr(), key.as_ptr(), value.as_ptr()) } {
            0 => Ok(()),
            _ => Err(self.error("passing a dict to the plugin")),
        }
    }

    /// Comparing keys can run code of the script.
    pub(crate) fn get(self, dict: &Object, key: &Object) -> Result<Option<Object>> {
        debug_assert!(dict.is_dict());
        unsafe {
            let value = Object::borrowed(PyDict_GetItemWithError(dict.as_ptr(), key.as_ptr()));
            if value.is_none() && !PyErr_Occurred().is_null() {
                return Err(self.error("looking up a name"));
            }
            Ok(value)
        }
    }

    /// The text of a string, `None` for everything else.
    pub(crate) fn text<'o>(self, value: &'o Object, name: &str) -> Result<Option<&'o str>> {
        self.try_text(value)
            .ok_or_else(|| self.error(&format!("reading '{name}'")))
    }

    /// `None` if there is an exception: a string can have halves of surrogate
    /// pairs, which UTF-8 has not.
    fn try_text(self, value: &Object) -> Option<Option<&str>> {
        let object = value.as_ptr();
        unsafe {
            if PyUnicode_Check(object) == 0 {
                return Some(None);
            }
            let mut length = 0;
            let data = PyUnicode_AsUTF8AndSize(object, &mut length);
            if data.is_null() {
                return None;
            }
            // SAFETY: belongs to the string, which cannot change.
            let bytes = std::slice::from_raw_parts(data.cast(), length as usize);
            Some(Some(std::str::from_utf8_unchecked(bytes)))
        }
    }

    pub(crate) fn call(self, function: &Object, args: &[&Object], name: &str) -> Result<Object> {
        self.try_call(function, args)
            .ok_or_else(|| self.error(name))
    }

    fn try_call(self, function: &Object, args: &[&Object]) -> Option<Object> {
        let mut pointers = [null_mut(); 4];
        let pointers = &mut pointers[..args.len()];
        for (pointer, arg) in pointers.iter_mut().zip(args) {
            *pointer = arg.as_ptr();
        }
        unsafe {
            let (args, count) = (pointers.as_ptr(), args.len());
            Object::owned(PyObject_Vectorcall(
                function.as_ptr(),
                args,
                count,
                null_mut(),
            ))
        }
    }

    /// Run source code with `globals` as its variables.
    pub(crate) fn run(self, source: &str, file: &CStr, globals: &Object) -> Result<()> {
        let code = self.compile(source, file)?;
        let globals = globals.as_ptr();
        match unsafe { Object::owned(PyEval_EvalCode(code.as_ptr(), globals, globals)) } {
            Some(_) => Ok(()),
            None => Err(self.error(LOADING_SCRIPT)),
        }
    }

    /// Run source code as a module, as classes look for theirs. Returns its
    /// variables.
    pub(crate) fn import(self, source: &str, file: &CStr, name: &CStr) -> Result<Object> {
        let code = self.compile(source, file)?;
        unsafe {
            let module = PyImport_ExecCodeModuleEx(name.as_ptr(), code.as_ptr(), file.as_ptr());
            let module = Object::owned(module).ok_or_else(|| self.error(LOADING_SCRIPT))?;
            let variables = Object::borrowed(PyModule_GetDict(module.as_ptr()));
            variables.ok_or_else(|| self.error(LOADING_SCRIPT))
        }
    }

    fn compile(self, source: &str, file: &CStr) -> Result<Object> {
        let source = std::ffi::CString::new(source)
            .map_err(|_| PluginError::Python(format!("{LOADING_SCRIPT}: it has a zero byte")))?;
        unsafe {
            let (flags, optimize) = (null_mut(), -1);
            Object::owned(Py_CompileStringExFlags(
                source.as_ptr(),
                file.as_ptr(),
                Py_file_input,
                flags,
                optimize,
            ))
        }
        .ok_or_else(|| self.error(LOADING_SCRIPT))
    }

    /// A type for objects with these attributes, in this order.
    pub(crate) fn record_type(
        self,
        name: &'static CStr,
        attributes: &[&'static CStr],
    ) -> Result<Object> {
        let field = |name: *const c_char| PyStructSequence_Field { name, doc: null() };
        let mut fields: Vec<_> = attributes.iter().map(|a| field(a.as_ptr())).collect();
        fields.push(field(null()));
        let mut description = PyStructSequence_Desc {
            name: name.as_ptr(),
            doc: null(),
            fields: fields.as_mut_ptr(),
            n_in_sequence: attributes.len() as _,
        };
        // SAFETY: the type keeps the names, but not the lists of them.
        unsafe { self.made(PyStructSequence_NewType(&mut description).cast()) }
    }

    /// An object of a type made by `record_type`.
    pub(crate) fn record<const N: usize>(
        self,
        kind: &Object,
        values: [Object; N],
    ) -> Result<Object> {
        unsafe {
            let record = self.made(PyStructSequence_New(kind.as_ptr().cast()))?;
            for (i, value) in values.into_iter().enumerate() {
                let value = value.into_ptr();
                PyStructSequence_SetItem(record.as_ptr(), i as Py_ssize_t, value);
            }
            Ok(record)
        }
    }

    /// A function that the host provides. `definition` has to stay.
    pub(crate) fn function(self, definition: &'static PyMethodDef) -> Result<Object> {
        let definition = std::ptr::from_ref(definition).cast_mut();
        unsafe { self.made(PyCFunction_New(definition, null_mut())) }
    }
}

const LOADING_SCRIPT: &str = "script load";

impl Object {
    /// Hand the reference over to a function that takes it.
    pub(crate) fn into_ptr(self) -> *mut PyObject {
        std::mem::ManuallyDrop::new(self).as_ptr()
    }
}
