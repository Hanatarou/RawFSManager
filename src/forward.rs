//! `forward!`: the public methods of a writer that only run one operation as
//! a transaction.

/// `forward!(run; fn name(arg: Type) = inner;)` writes `fn name(&mut self,
/// arg: Type)` as `self.run(|t| t.inner(arg))`.
macro_rules! forward {
    ($run:ident; $($(#[$meta:meta])* $vis:vis fn $name:ident($($arg:ident: $ty:ty),*) = $inner:ident;)*) => {
        $(
            $(#[$meta])*
            $vis fn $name(&mut self, $($arg: $ty),*) -> $crate::fs_core::Result<()> {
                self.$run(|t| t.$inner($($arg),*))
            }
        )*
    };
}
