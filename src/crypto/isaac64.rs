//! WeChat Moments / Channels CDN 媒体流的 ISAAC-64 异或解密。
//!
//! 微信朋友圈 CDN 加密规则（实测校验通过）：
//! - 使用标准 Bob Jenkins ISAAC-64，`randrsl[0] = seed`，其余 255 个 word 为 0，执行两轮初始化
//! - 每生成 256 个 `u64` 块，按 **逆序**（`255..=0`）转大端序字节流，与密文逐字节 XOR
//! - 图片（`type=2`，`<url key="...">`）：全文件 XOR
//! - 视频（`type=6`，`<enc key="...">`）：仅前 `VIDEO_ENCRYPT_PREFIX_LEN`（128 KiB）XOR

/// 朋友圈视频 CDN 仅加密前 128 KiB（131,072 字节）。
pub const VIDEO_ENCRYPT_PREFIX_LEN: usize = 131_072;

const GOLDEN: u64 = 0x9e37_79b9_7f4a_7c13;

struct Isaac64 {
    randrsl: [u64; 256],
    mm: [u64; 256],
    aa: u64,
    bb: u64,
    cc: u64,
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn mix(
    a: &mut u64,
    b: &mut u64,
    c: &mut u64,
    d: &mut u64,
    e: &mut u64,
    f: &mut u64,
    g: &mut u64,
    h: &mut u64,
) {
    *a = a.wrapping_sub(*e);
    *f ^= *h >> 9;
    *h = h.wrapping_add(*a);
    *b = b.wrapping_sub(*f);
    *g ^= *a << 9;
    *a = a.wrapping_add(*b);
    *c = c.wrapping_sub(*g);
    *h ^= *b >> 23;
    *b = b.wrapping_add(*c);
    *d = d.wrapping_sub(*h);
    *a ^= *c << 15;
    *c = c.wrapping_add(*d);
    *e = e.wrapping_sub(*a);
    *b ^= *d >> 14;
    *d = d.wrapping_add(*e);
    *f = f.wrapping_sub(*b);
    *c ^= *e << 20;
    *e = e.wrapping_add(*f);
    *g = g.wrapping_sub(*c);
    *d ^= *f >> 17;
    *f = f.wrapping_add(*g);
    *h = h.wrapping_sub(*d);
    *e ^= *g << 14;
    *g = g.wrapping_add(*h);
}

impl Isaac64 {
    fn new(seed: u64) -> Self {
        let mut randrsl = [0u64; 256];
        let mut mm = [0u64; 256];
        randrsl[0] = seed;

        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) = (
            GOLDEN, GOLDEN, GOLDEN, GOLDEN, GOLDEN, GOLDEN, GOLDEN, GOLDEN,
        );
        for _ in 0..4 {
            mix(&mut a, &mut b, &mut c, &mut d, &mut e, &mut f, &mut g, &mut h);
        }

        for i in (0..256).step_by(8) {
            a = a.wrapping_add(randrsl[i]);
            b = b.wrapping_add(randrsl[i + 1]);
            c = c.wrapping_add(randrsl[i + 2]);
            d = d.wrapping_add(randrsl[i + 3]);
            e = e.wrapping_add(randrsl[i + 4]);
            f = f.wrapping_add(randrsl[i + 5]);
            g = g.wrapping_add(randrsl[i + 6]);
            h = h.wrapping_add(randrsl[i + 7]);
            mix(&mut a, &mut b, &mut c, &mut d, &mut e, &mut f, &mut g, &mut h);
            mm[i] = a;
            mm[i + 1] = b;
            mm[i + 2] = c;
            mm[i + 3] = d;
            mm[i + 4] = e;
            mm[i + 5] = f;
            mm[i + 6] = g;
            mm[i + 7] = h;
        }

        for i in (0..256).step_by(8) {
            a = a.wrapping_add(mm[i]);
            b = b.wrapping_add(mm[i + 1]);
            c = c.wrapping_add(mm[i + 2]);
            d = d.wrapping_add(mm[i + 3]);
            e = e.wrapping_add(mm[i + 4]);
            f = f.wrapping_add(mm[i + 5]);
            g = g.wrapping_add(mm[i + 6]);
            h = h.wrapping_add(mm[i + 7]);
            mix(&mut a, &mut b, &mut c, &mut d, &mut e, &mut f, &mut g, &mut h);
            mm[i] = a;
            mm[i + 1] = b;
            mm[i + 2] = c;
            mm[i + 3] = d;
            mm[i + 4] = e;
            mm[i + 5] = f;
            mm[i + 6] = g;
            mm[i + 7] = h;
        }

        Self {
            randrsl,
            mm,
            aa: 0,
            bb: 0,
            cc: 0,
        }
    }

    fn next_block(&mut self) {
        self.cc = self.cc.wrapping_add(1);
        self.bb = self.bb.wrapping_add(self.cc);
        for i in 0..256 {
            let x = self.mm[i];
            match i & 3 {
                0 => self.aa = !(self.aa ^ (self.aa << 21)),
                1 => self.aa ^= self.aa >> 5,
                2 => self.aa ^= self.aa << 12,
                _ => self.aa ^= self.aa >> 33,
            }
            self.aa = self.mm[(i + 128) & 255].wrapping_add(self.aa);
            let y = self.mm[((x >> 3) & 255) as usize]
                .wrapping_add(self.aa)
                .wrapping_add(self.bb);
            self.mm[i] = y;
            self.bb = self.mm[((y >> 11) & 255) as usize].wrapping_add(x);
            self.randrsl[i] = self.bb;
        }
    }
}

/// 原地用 ISAAC-64 密钥流异或整段数据（朋友圈图片加密模式）。
pub fn xor_in_place(seed: u64, data: &mut [u8]) {
    if seed == 0 || data.is_empty() {
        return;
    }
    let mut state = Isaac64::new(seed);
    let mut pos = 0usize;
    let total = data.len();
    while pos < total {
        state.next_block();
        for &word in state.randrsl.iter().rev() {
            let kb = word.to_be_bytes();
            let remain = total - pos;
            if remain >= 8 {
                for j in 0..8 {
                    data[pos + j] ^= kb[j];
                }
                pos += 8;
            } else {
                for j in 0..remain {
                    data[pos + j] ^= kb[j];
                }
                return;
            }
        }
    }
}

/// 原地仅对前 `max_bytes` 字节执行 ISAAC-64 异或（朋友圈视频前 128 KiB 加密模式）。
pub fn xor_prefix_in_place(seed: u64, data: &mut [u8], max_bytes: usize) {
    let len = data.len().min(max_bytes);
    xor_in_place(seed, &mut data[..len]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xor_in_place_is_symmetric_across_multiple_blocks() {
        let orig: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let mut buf = orig.clone();
        xor_in_place(17292172851691703432, &mut buf);
        assert_ne!(buf, orig);
        xor_in_place(17292172851691703432, &mut buf);
        assert_eq!(buf, orig);
    }

    #[test]
    fn xor_prefix_leaves_tail_untouched() {
        let mut buf = vec![0xAAu8; 32];
        xor_prefix_in_place(1437086259, &mut buf, 12);
        assert_ne!(&buf[..12], &[0xAAu8; 12]);
        assert_eq!(&buf[12..], &[0xAAu8; 20]);
    }

    #[test]
    fn matches_verified_wechat_cdn_jpeg_header_vector() {
        // 实测样本：key=17292172851691703432，密文前 8 字节解密后为 JPEG JFIF 头
        let mut head = [0xcf, 0x2c, 0xf8, 0xda, 0x3b, 0xed, 0x42, 0x66];
        xor_in_place(17292172851691703432, &mut head);
        assert_eq!(head, [0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46]);
    }

    #[test]
    fn matches_verified_wechat_cdn_mp4_header_vector() {
        // 实测样本：key=1437086259，密文前 12 字节解密后为 MP4 ftypisom 头
        let mut head = [
            0x68, 0x28, 0x83, 0xa4, 0xfb, 0x74, 0x74, 0xbb, 0x8c, 0xba, 0x22, 0xd1,
        ];
        xor_prefix_in_place(1437086259, &mut head, VIDEO_ENCRYPT_PREFIX_LEN);
        assert_eq!(&head[4..12], b"ftypisom");
    }
}
