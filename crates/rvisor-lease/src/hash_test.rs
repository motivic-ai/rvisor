use super::*;

#[test]
fn build_hasher_uses_distinct_non_zero_seeds() {
    let h1 = FastBuildHasher::new();
    let h2 = FastBuildHasher::new();
    assert_ne!(h1.seed, 0);
    assert_ne!(h2.seed, 0);
    assert_ne!(h1.seed, h2.seed);

    let h1_clone = h1;
    assert_eq!(
        h1.hash_one("tenant/resource-1"),
        h1_clone.hash_one("tenant/resource-1")
    );
    assert_ne!(
        h1.hash_one("tenant/resource-1"),
        h2.hash_one("tenant/resource-1")
    );
}
