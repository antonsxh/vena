//! Stands in for the crate of the same name, which only the SDK's SQLite stores use. They ask for
//! the number of processor cores to choose how many connections a database may have. Vena sets that
//! itself, but the question is asked anyway, and the real crate answers it from /proc/cpuinfo,
//! where Linux looks up the clock rate of every processor first: 7 ms for 72 of them, at every
//! start.

/// How many threads this process can run at once.
pub fn get() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

/// The same: nobody here depends on the difference between threads and cores.
pub fn get_physical() -> usize {
    get()
}
