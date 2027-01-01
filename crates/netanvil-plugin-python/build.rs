//! Looks at the Python that this build uses: `python3`, or `PYO3_PYTHON`.

fn main() {
    // `Py_3_14` and the like.
    pyo3_build_config::use_pyo3_cfgs();
    let python = pyo3_build_config::get();
    let version = python.version();
    assert!(
        (version.major, version.minor) >= (3, 12),
        "Python plugins need Python 3.12 or later, but this is {version}: older versions have \
         one lock for all interpreters of a process. Set PYO3_PYTHON to another one"
    );
    assert!(
        !python.target_abi().kind().is_free_threaded(),
        "Python plugins do not support the free-threaded build of Python. They do not need it, \
         as every core has an interpreter of its own. Set PYO3_PYTHON to another one"
    );
}
