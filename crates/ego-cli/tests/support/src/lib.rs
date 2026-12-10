//! Shared fixtures compiled as a dev-dependency of the suites that use them.

pub mod cli;

/// Supply Cargo's executable path from the integration target, where it is defined.
#[macro_export]
macro_rules! cli_fixture {
    () => {
        pub mod support {
            pub use $crate::cli::*;

            pub struct CliBinary;

            impl CliProgram for CliBinary {
                fn path() -> &'static str {
                    env!("CARGO_BIN_EXE_ego")
                }
            }

            pub type Ego = $crate::cli::Ego<CliBinary>;
            pub type Places = $crate::cli::Places<CliBinary>;
        }
    };
}
