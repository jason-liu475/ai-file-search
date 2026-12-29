use ai_file_search_core::PathId;

#[test]
fn normalizes_redundant_current_directory_segments() {
    let path = PathId::from_user_path("./Documents/./Report.txt");

    assert_eq!(path.as_normalized(), "Documents/Report.txt");
}

#[test]
fn normalizes_windows_separators_to_forward_slashes() {
    let path = PathId::from_user_path("Documents\\Invoices\\June.pdf");

    assert_eq!(path.as_normalized(), "Documents/Invoices/June.pdf");
}

#[test]
fn normalization_preserves_parent_segments_dotfiles_and_unicode() {
    for (input, expected) in [
        ("", ""),
        (r"/.\\//./", ""),
        (r"\\host\share//./.git\..\file.", "host/share/.git/../file."),
        ("a//b/.//c/.", "a/b/c"),
        ("./../..././.env", "../.../.env"),
        ("a\\\u{6587}//b\tc/", "a/\u{6587}/b\tc"),
        ("a/\u{6587}/b\tc", "a/\u{6587}/b\tc"),
    ] {
        let path = PathId::from_user_path(input);
        assert_eq!(path.as_normalized(), expected, "{input:?}");
        assert_eq!(PathId::from_user_path(path.as_normalized()), path);
    }
}

#[test]
fn path_id_needs_only_a_slice_handle_inline() {
    assert_eq!(size_of::<PathId>(), size_of::<&str>());
}
