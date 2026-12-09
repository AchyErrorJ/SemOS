use sem_git_core::{commit_object, encode_loose, hash_object, hex, object_bytes, ObjectId};
use std::fs;
use std::path::Path;

fn store(repo: &Path, raw: &[u8]) -> ObjectId {
    let zero = raw.iter().position(|&b| b == 0).unwrap();
    let header = std::str::from_utf8(&raw[..zero]).unwrap();
    let (kind, _) = header.split_once(' ').unwrap();
    let id = hash_object(kind, &raw[zero + 1..]);
    let name = hex(&id);
    let dir = repo.join("objects").join(&name[..2]);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(&name[2..]), encode_loose(raw)).unwrap();
    id
}

fn main() {
    let repo = std::env::args().nth(1).expect("bare repository path");
    let repo = Path::new(&repo);
    let blob = store(repo, &object_bytes("blob", b"hello from SemOS\n"));
    let mut tree = b"100644 hello.txt\0".to_vec();
    tree.extend_from_slice(&blob);
    let tree = store(repo, &object_bytes("tree", &tree));
    let first = store(repo, &commit_object(&tree, None, "first SemOS commit"));
    let second = store(repo, &commit_object(&tree, Some(&first), "second SemOS commit"));
    fs::write(repo.join("refs/heads/master"), format!("{}\n", hex(&second))).unwrap();
}
