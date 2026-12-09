#![no_std]

extern crate alloc;

mod object;
mod sha1;

pub use object::{
    commit_object, decode_loose, encode_loose, hash_object, hex, object_bytes,
    parse_commit, parse_hex, tree_entries, Commit, ObjectId, TreeEntry,
};
