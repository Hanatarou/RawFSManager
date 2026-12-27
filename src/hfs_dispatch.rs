//! Shared dispatch of the HFS and HFS+ engines.

/// The `Engine` methods that HFS and HFS+ implement alike: check that writing
/// is possible and hand over to the writer (`can_write`, then `w_*`).
macro_rules! hfs_write_dispatch {
    () => {
        fn writable(&self) -> bool {
            self.writable && self.refusal.is_none()
        }

        fn write_from(&mut self, path: &str, len: u64, data: &mut dyn std::io::Read) -> Result<()> {
            self.can_write()?;
            self.w_write_from(path, len, data)
        }

        fn make_dir(&mut self, path: &str) -> Result<()> {
            self.can_write()?;
            self.w_make_dir(path)
        }

        fn delete(&mut self, path: &str, recursive: bool) -> Result<()> {
            self.can_write()?;
            self.w_delete(path, recursive)
        }

        fn set_attribute(&mut self, path: &str, name: &str, value: Option<&[u8]>) -> Result<()> {
            self.can_write()?;
            self.w_set_attribute(path, name, value)
        }
    };
}
