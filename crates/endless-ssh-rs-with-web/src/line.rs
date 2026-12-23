use crate::random::GetRandom;

pub(crate) fn randline_from(mut rng: impl GetRandom, max_length: usize) -> Box<[u8]> {
    // endless-ssh in C uses 3 + rand(s) % (maxlen - 2): for rand(s) 47 and maxlen 50, the length is 3 + (47 % 48) = 50
    // an inclusive range gives the same lengths without the - 2
    // the minimum of 3 is one printable byte and the CRLF
    let length = rng.gen_range(3..=max_length);

    let mut buffer = Box::<[u8]>::new_uninit_slice(length);

    let (line, crlf) = buffer.split_at_mut(length - 2);

    for c in line {
        // printable ASCII
        c.write(rng.gen_range(b' '..=b'~'));
    }

    crlf.write_copy_of_slice(b"\r\n");

    // SAFETY: `line` and `crlf` are the full buffer, and the two slices are initialized
    let mut buffer = unsafe { buffer.assume_init() };

    // a line before the version string must not start with "SSH-" (RFC 4253, section 4.2)
    if buffer.starts_with(b"SSH-") {
        buffer[0] = b'X';
    }

    buffer
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use crate::line::randline_from;
    use crate::test_utils::mock_rng;

    const MAX_LENGTH: usize = 255;

    #[test]
    fn randline_from_writes_every_printable_byte() {
        let printable = (b' '..=b'~').collect::<Vec<_>>();
        let expected = [&printable, b"\r\n".as_slice()].concat();

        assert_eq!(
            &*randline_from(mock_rng(printable, MAX_LENGTH), MAX_LENGTH),
            expected
        );
    }

    #[test]
    fn randline_from_ends_with_crlf() {
        assert_eq!(
            &*randline_from(mock_rng(*b"a", MAX_LENGTH), MAX_LENGTH),
            b"a\r\n"
        );
        assert_eq!(
            &*randline_from(mock_rng(*b"abcdef", MAX_LENGTH), MAX_LENGTH),
            b"abcdef\r\n"
        );
    }

    #[test]
    fn randline_from_fills_line_of_maximum_length() {
        const BYTES: [u8; MAX_LENGTH - 2] = [b'a'; MAX_LENGTH - 2];

        let line = randline_from(mock_rng(BYTES, MAX_LENGTH), MAX_LENGTH);

        assert_eq!(&*line, [BYTES.as_slice(), b"\r\n"].concat());
    }

    #[test]
    fn randline_from_replaces_ssh_prefix() {
        assert_eq!(
            &*randline_from(mock_rng(*b"SSH-", MAX_LENGTH), MAX_LENGTH),
            b"XSH-\r\n"
        );
        assert_eq!(
            &*randline_from(mock_rng(*b"SSH-2.0", MAX_LENGTH), MAX_LENGTH),
            b"XSH-2.0\r\n"
        );
    }

    #[test]
    fn randline_from_keeps_ssh_without_dash() {
        assert_eq!(
            &*randline_from(mock_rng(*b"SSH", MAX_LENGTH), MAX_LENGTH),
            b"SSH\r\n"
        );
    }
}
