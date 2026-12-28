**graph:** Rust method lookup follows tuple variant constructors such as `Error::Io(err).with_path(path)`, including when the value is assigned to a local first.
