//! The Standard symbolic ranker. Keep the original bytes for
//! portable snapshots, including when checking out sources on Windows.
pub const PROFILE: &str = "sparse-both";
pub const WIDTH: usize = 42;
pub const SHA: &str = "d00f9da6d0007bf726327839c3858f2e8c916f957ba17a8af92c0509a3f82941";
pub const WEIGHTS: &[u8] = include_bytes!("models/A_both.txt");
