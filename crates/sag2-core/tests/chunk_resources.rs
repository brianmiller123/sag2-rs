//! Embedded-resource exclusion matches `data:` and `<svg>...</svg>` markers
//! ASCII case-insensitively (`ChunkProfile::RESOURCES`).

use sag2_core::{chunk_document, chunk_document_with, source_content_from, ChunkProfile};

#[test]
fn resource_profile_excludes_mixed_case_data_uris_and_svg_blocks() {
    let lower = "# R\nSee data:image/png;base64,AAAA tail.\n\n\
                 <svg width=\"1\"><path d=\"M0\"/></svg>\n\n\
                 After.\n";
    let mixed = "# R\nSee DATA:image/png;base64,AAAA tail.\n\n\
                 <Svg width=\"1\"><path d=\"M0\"/></SvG>\n\n\
                 After.\n";

    let lower_chunks = chunk_document_with(lower, 512, Some("guide.md"), ChunkProfile::RESOURCES)
        .expect("a valid target");
    let mixed_chunks = chunk_document_with(mixed, 512, Some("guide.md"), ChunkProfile::RESOURCES)
        .expect("a valid target");

    // The two documents differ only in the ASCII case of the excluded markers,
    // so both must yield the exact same chunks and spans.
    assert_eq!(mixed_chunks, lower_chunks);

    let characters: Vec<char> = mixed.chars().collect();
    for chunk in &mixed_chunks {
        assert!(!chunk.content.contains("DATA:image"), "{chunk:?}");
        assert!(!chunk.content.contains("base64"), "{chunk:?}");
        assert!(!chunk.content.contains("<Svg"), "{chunk:?}");
        assert!(!chunk.content.contains("</SvG>"), "{chunk:?}");
        assert_eq!(
            source_content_from(&characters, &chunk.spans),
            chunk.content,
            "spans must still index the unfiltered text"
        );
    }
    assert!(mixed_chunks
        .iter()
        .any(|chunk| chunk.content.contains("See") && chunk.content.contains("tail.")));
    assert!(mixed_chunks
        .iter()
        .any(|chunk| chunk.content.contains("After.")));

    // Under the default profile the markers stay intact.
    let default = chunk_document(mixed, 512, Some("guide.md")).expect("a valid target");
    assert!(default
        .iter()
        .any(|chunk| chunk.content.contains("DATA:image")));
    assert!(default.iter().any(|chunk| chunk.content.contains("<Svg")));
}
