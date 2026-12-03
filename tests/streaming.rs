use std::io::{self, Write};
use std::str;

use pdf_writer::writers::Catalog;
use pdf_writer::{Chunk, Name, Ref, StreamLength, StreamingPdf};

#[test]
fn stream_lengths_payloads_and_classic_offsets() {
    const BLOCK: usize = 32 * 1024;
    const BLOCKS: usize = 65;
    const TAIL: &[u8] = b"\0\xff\nendstream\nendobj\nxref\r";
    let size = BLOCK * BLOCKS + TAIL.len();
    let pages = Ref::new(1);
    let stream = Ref::new(2);
    let catalog = Ref::new(3);
    let length_id = Ref::new(4);
    for length in [StreamLength::Known(size), StreamLength::Indirect(length_id)] {
        let mut pdf = StreamingPdf::new(Vec::new(), 1, 7).unwrap();
        let mut before = Chunk::new();
        before.indirect(catalog).start::<Catalog>().pages(pages);
        pdf.write_chunk(&before).unwrap();
        pdf.write_stream(
            stream,
            length,
            |dict| {
                dict.insert(Name(b"Params"))?.dict().pair(Name(b"Length"), 19);
                Ok(())
            },
            |body| {
                for n in 0..BLOCKS {
                    body.write_all(&[n as u8; BLOCK])?;
                }
                body.write_all(TAIL)
            },
        )
        .unwrap();
        let mut after = Chunk::new();
        after.pages(pages).kids([]).count(0);
        pdf.write_chunk(&after).unwrap();
        let bytes = pdf.finish(catalog, Ref::new(5)).unwrap();

        // Follow startxref and read the object positions from the table itself.
        let mut footer = bytes.rsplit(|&b| b == b'\n');
        assert_eq!(footer.next().unwrap(), b"%%EOF");
        let xref: usize =
            str::from_utf8(footer.next().unwrap()).unwrap().parse().unwrap();
        assert_eq!(footer.next().unwrap(), b"startxref");
        let mut lines = str::from_utf8(&bytes[xref..]).unwrap().lines();
        assert_eq!(lines.next(), Some("xref"));
        let objects = if length == StreamLength::Known(size) { 3 } else { 4 };
        assert_eq!(lines.next().unwrap(), format!("0 {}", objects + 1));
        assert_eq!(lines.next(), Some("0000000000 65535 f"));
        let mut offsets = vec![0];
        for id in 1..=objects {
            let line = lines.next().unwrap();
            assert_eq!(&line[10..], " 00000 n");
            let offset = line[..10].parse::<usize>().unwrap();
            assert!(bytes[offset..].starts_with(format!("{id} 0 obj\n").as_bytes()));
            offsets.push(offset);
        }
        assert_eq!(lines.next(), Some("trailer"));
        assert_eq!(&bytes[offsets[3]..offsets[2]], before.as_bytes());
        assert_eq!(&bytes[offsets[1]..xref], after.as_bytes());

        let stream_end = if objects == 4 { offsets[4] } else { offsets[1] };
        let object = &bytes[offsets[2]..stream_end];
        let (header, data) = object.split_at(
            memchr::memmem::find(object, b"\nstream\n").unwrap() + b"\nstream\n".len(),
        );
        let mut keys = str::from_utf8(header).unwrap().lines();
        assert_eq!(keys.next(), Some("2 0 obj"));
        assert_eq!(keys.next(), Some("<<"));
        let entry = keys.next().unwrap().strip_prefix("  /Length ").unwrap();
        let declared: usize = if objects == 4 {
            assert_eq!(entry, "4 0 R");
            let length_obj = str::from_utf8(&bytes[stream_end..offsets[1]]).unwrap();
            length_obj
                .strip_prefix("4 0 obj\n")
                .unwrap()
                .strip_suffix("\nendobj\n\n")
                .unwrap()
                .parse()
                .unwrap()
        } else {
            entry.parse().unwrap()
        };
        assert_eq!(
            keys.collect::<Vec<_>>(),
            ["  /Params <<", "    /Length 19", "  >>", ">>", "stream"]
        );
        assert_eq!(declared, size);
        let (payload, end) = data.split_at(declared);
        assert_eq!(end, b"\nendstream\nendobj\n\n");
        let (blocks, tail) = payload.split_at(BLOCK * BLOCKS);
        for (n, block) in blocks.chunks(BLOCK).enumerate() {
            assert!(block.iter().all(|&b| b == n as u8));
        }
        assert_eq!(tail, TAIL);
    }
}

struct WriteFn<F>(F);

impl<F: FnMut(&[u8]) -> io::Result<usize>> Write for WriteFn<F> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
#[cfg(target_pointer_width = "64")]
fn borrowed_blocks_and_wide_xref_offsets() {
    use std::cell::Cell;

    // The sink retains only metadata while counting the entire logical file.
    let source = vec![0xab; 1024 * 1024];
    const REPEATS: usize = 10_000;
    let size = source.len() * REPEATS;
    let catalog = Ref::new(1);
    for length in [StreamLength::Known(size), StreamLength::Indirect(Ref::new(3))] {
        let written = Cell::new(0);
        let producing = Cell::new(false);
        let mut metadata = Vec::new();
        let sink = WriteFn(|block: &[u8]| {
            if producing.get() {
                let offset = written.get();
                assert_eq!(block.as_ptr(), source[offset % source.len()..].as_ptr());
                assert!(block.len() < source.len());
                written.set(offset + block.len());
            } else {
                metadata.extend_from_slice(block);
            }
            Ok(block.len())
        });
        let mut pdf = StreamingPdf::new(sink, 1, 7).unwrap();
        pdf.write_stream(
            Ref::new(2),
            length,
            |_| Ok(()),
            |body| {
                producing.set(true);
                for n in 1..=REPEATS {
                    body.write_all(&source)?;
                    assert_eq!(written.get(), n * source.len());
                }
                producing.set(false);
                Ok(())
            },
        )
        .unwrap();
        let mut chunk = Chunk::new();
        chunk.indirect(catalog).start::<Catalog>();
        pdf.write_chunk(&chunk).unwrap();
        let xref_id = if length == StreamLength::Known(size) { 3 } else { 4 };
        pdf.finish(catalog, Ref::new(xref_id)).unwrap();

        let find = |s: &[u8]| memchr::memmem::find(&metadata, s).unwrap();
        let object = |id| find(format!("{id} 0 obj\n").as_bytes());
        let xref = object(xref_id);
        let mut offsets = vec![object(1) + size, object(2)];
        if let StreamLength::Indirect(id) = length {
            let at = object(id.get());
            assert!(
                metadata[at..].starts_with(format!("3 0 obj\n{size}\nendobj").as_bytes())
            );
            offsets.push(at + size);
        } else {
            assert!(metadata[object(2)..]
                .starts_with(format!("2 0 obj\n<<\n  /Length {size}\n").as_bytes()));
        }
        offsets.push(xref + size);
        let header_end = memchr::memmem::find(&metadata[xref..], b"\nstream\n").unwrap();
        let header = str::from_utf8(&metadata[xref..xref + header_end]).unwrap();
        assert!(header.contains("/Type /XRef"));
        assert!(header.contains("/W [1 5 2]"));
        assert!(header.contains(&format!("/Index [0 {}]", xref_id + 1)));
        let data = &metadata[xref + header_end + b"\nstream\n".len()..];
        let (table, suffix) = data.split_at((offsets.len() + 1) * 8);
        assert!(suffix.starts_with(b"\nendstream\nendobj"));

        assert_eq!(&table[..8], &[0, 0, 0, 0, 0, 0, 255, 255]);
        for (row, offset) in table[8..].chunks(8).zip(offsets) {
            assert_eq!(row[0], 1);
            assert_eq!(&row[1..6], &offset.to_be_bytes()[3..]);
            assert_eq!(&row[6..8], &[0, 0]);
        }
        assert!(
            metadata.ends_with(format!("startxref\n{}\n%%EOF", xref + size).as_bytes())
        );
    }
}

#[test]
fn late_producer_error_and_length_mismatch_poison_the_pdf() {
    for expected in [2, 3, 4] {
        let mut sink = Vec::new();
        let mut pdf = StreamingPdf::new(&mut sink, 1, 7).unwrap();
        let error = pdf
            .write_stream(
                Ref::new(2),
                StreamLength::Known(expected),
                |_| Ok(()),
                |body| {
                    body.write_all(b"abc")?;
                    if expected == 3 {
                        return Err(io::Error::other("late producer failure"));
                    }
                    Ok(())
                },
            )
            .unwrap_err();
        if expected == 3 {
            assert_eq!(error.to_string(), "late producer failure");
        } else {
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
        assert!(pdf.write_chunk(&Chunk::new()).is_err());
        assert!(pdf.finish(Ref::new(1), Ref::new(3)).is_err());
        assert!(sink.ends_with(b"\nstream\nabc"));
    }
}

#[test]
fn short_and_failed_writes_poison_every_part_of_the_object() {
    for prefix in [b"2 0 obj".as_slice(), b"payload", b"\nendstream", b"3 0 obj"] {
        for short in [false, true] {
            let mut emitted = Vec::new();
            let sink = WriteFn(|block: &[u8]| {
                if block.starts_with(prefix) {
                    if short {
                        emitted.push(block[0]);
                        return Ok(1);
                    }
                    return Err(io::Error::other("sink failure"));
                }
                emitted.extend_from_slice(block);
                Ok(block.len())
            });
            let mut pdf = StreamingPdf::new(sink, 1, 7).unwrap();
            let result = pdf.write_stream(
                Ref::new(2),
                StreamLength::Indirect(Ref::new(3)),
                |_| Ok(()),
                |body| {
                    body.write_all(b"first block")?;
                    let result = body.write_all(b"payload");
                    if prefix == b"payload" {
                        assert!(result.is_err());
                        assert!(body.write_all(b"retry").is_err());
                        return Ok(());
                    }
                    result
                },
            );
            assert!(result.is_err());
            assert!(pdf.finish(Ref::new(1), Ref::new(4)).is_err());
            assert!(!emitted.ends_with(b"%%EOF"));
        }
    }
}

#[test]
fn reserved_length_key_and_reused_length_id_are_rejected() {
    let id = Ref::new(1);
    for length in [StreamLength::Known(0), StreamLength::Indirect(id)] {
        let mut sink = Vec::new();
        let mut pdf = StreamingPdf::new(&mut sink, 1, 7).unwrap();
        let error = pdf
            .write_stream(
                id,
                length,
                |dict| {
                    assert_eq!(length, StreamLength::Known(0));
                    dict.pair(Name(b"Length"), 99)?;
                    Ok(())
                },
                |_| panic!("invalid dictionary reached the body"),
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(pdf.finish(id, Ref::new(2)).is_err());
        assert!(sink.starts_with(b"%PDF-"));
        assert!(!sink.windows(3).any(|s| s == b"obj"));
    }
}
