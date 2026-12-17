// 当前预设只有一至两个字母。表中新增更长的品种时，构建会拒绝未覆盖的键。
pub fn product_index(product: &str) -> Option<usize> {
    let letter = |c: u8| {
        c.is_ascii_alphabetic()
            .then(|| usize::from(c.to_ascii_uppercase() - b'A'))
    };
    match product.as_bytes() {
        [a] => letter(*a),
        [a, b] => Some(26 + letter(*a)? * 26 + letter(*b)?),
        _ => None,
    }
}
