use rand::RngExt as _;

pub(crate) fn randline(max_length: usize) -> Box<[u8]> {
    let mut rng = ::rand::rng();

    // original did 3 + rand(s) % (maxlen - 2)
    // so if rand(s) was 47, maxlen 50, the outcome is 3 + (47 % 48)
    // we have a length of 50
    // with a range we don't need to do - 2
    // at least one printable byte before the CRLF
    let length = rng.random_range(3..=max_length);

    // printable ASCII
    randline_from(length, || rng.random_range(b' '..=b'~'))
}

fn randline_from(length: usize, mut random_byte: impl FnMut() -> u8) -> Box<[u8]> {
    let mut buffer = Box::<[u8]>::new_uninit_slice(length);

    let (line, crlf) = buffer.split_at_mut(length - 2);

    for c in line {
        c.write(random_byte());
    }

    crlf.write_copy_of_slice(b"\r\n");

    // SAFETY: `line` and `crlf` are the full buffer, and both are initialized
    let mut buffer = unsafe { buffer.assume_init() };

    // ensure start doesn't begin with "SSH-"
    if buffer.starts_with(b"SSH-") {
        buffer[0] = b'X';
    }

    buffer
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::iter::repeat_with;

    use pretty_assertions::assert_eq;

    use crate::line::{randline, randline_from};

    /// Calls `randline_from` with `bytes` as the random bytes.
    fn randline_with(bytes: &[u8]) -> Box<[u8]> {
        let mut random_bytes = bytes.iter().copied();

        randline_from(bytes.len() + b"\r\n".len(), || {
            random_bytes.next().expect("one call for each byte")
        })
    }

    #[test]
    fn randline_uses_every_length() {
        let lengths = repeat_with(|| randline(4).len())
            .take(1000)
            .collect::<BTreeSet<_>>();

        assert_eq!(lengths, BTreeSet::from([3, 4]));
    }

    #[test]
    fn randline_uses_every_printable_byte() {
        let bytes = repeat_with(|| randline(50))
            .take(1000)
            .flat_map(|line| line.into_iter().rev().skip(b"\r\n".len()))
            .collect::<BTreeSet<_>>();

        assert_eq!(bytes, (b' '..=b'~').collect::<BTreeSet<_>>());
    }

    #[test]
    fn randline_from_ends_with_crlf() {
        assert_eq!(&*randline_with(b"a"), b"a\r\n");
        assert_eq!(&*randline_with(b"abcdef"), b"abcdef\r\n");
    }

    #[test]
    fn randline_from_replaces_ssh_prefix() {
        assert_eq!(&*randline_with(b"SSH-"), b"XSH-\r\n");
        assert_eq!(&*randline_with(b"SSH-2.0"), b"XSH-2.0\r\n");
    }

    #[test]
    fn randline_from_keeps_ssh_without_dash() {
        assert_eq!(&*randline_with(b"SSH"), b"SSH\r\n");
    }
}
