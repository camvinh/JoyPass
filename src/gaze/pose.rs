//! 478 个点 → 头部位姿。与 MediaPipe 的 geometry pipeline 同样的算法。

use crate::gaze::nn::{Fields, Val};

type V3 = [f64; 3];

pub struct Pose {
    /// (点的编号, 权重, 标准脸上的位置（厘米）)
    basis: Vec<(usize, f64, V3)>,
}

#[derive(Clone, Copy, Debug)]
pub struct Head {
    pub yaw: f64,
    pub pitch: f64,
    pub roll: f64,
    pub at: V3,
}

impl Head {
    /// 相对摄像头的左右、上下角度（度）。
    /// 头朝摄像头时，几何上 yaw = −方位角；关键点模型只看裁剪图，yaw 里只含约一半，所以加一半。
    pub fn facing(&self) -> (f32, f32) {
        let bearing = self.at[0].atan2(-self.at[2]).to_degrees();
        ((self.yaw + SIDE * bearing) as f32, self.pitch as f32)
    }
}

/// 关键点模型只看裁剪图，yaw 只含约一半方位角。
const SIDE: f64 = 0.5;

/// 相似变换：旋转 × 缩放 + 平移
struct Fit {
    r: [V3; 3],
    s: f64,
    t: V3,
}

/// MediaPipe 假定的摄像头：竖直视角 63°，近平面 1
const TAN: f64 = 0.612_800_788_139_931_7;

/// 读元数据：标准脸的所有顶点（每个 5 个数：位置 3、贴图 2）和参与拟合的点。
fn parse(meta: &[u8]) -> Option<(Vec<f64>, Vec<(usize, f64)>)> {
    let (mut verts, mut pairs) = (vec![], vec![]);
    for (f, v) in Fields(meta) {
        match (f, v) {
            (1, Val::Bytes(b)) => {
                for (f, v) in Fields(b) {
                    if let (3, Val::Bytes(x)) = (f, v) {
                        if x.len() % 4 != 0 {
                            return None;
                        }
                        verts.extend(x.chunks_exact(4).map(|y| f32::from_le_bytes(y.try_into().unwrap()) as f64));
                    }
                }
            }
            (2, Val::Bytes(b)) => {
                let (mut id, mut w) = (0usize, 0.0);
                for (f, v) in Fields(b) {
                    match (f, v) {
                        (1, Val::Int(i)) => id = i as usize,
                        (2, Val::Bytes(x)) => w = f32::from_le_bytes(x.try_into().ok()?) as f64,
                        _ => {}
                    }
                }
                pairs.push((id, w));
            }
            _ => {}
        }
    }
    Some((verts, pairs))
}

impl Pose {
    pub fn load(meta: &[u8]) -> Option<Pose> {
        let (verts, pairs) = parse(meta)?;
        let mut basis = vec![];
        for (i, w) in pairs {
            if i >= 478 || !w.is_finite() {
                return None;
            }
            let s = i.checked_mul(5)?;
            let p = verts.get(s..s.checked_add(3)?)?;
            if p.iter().any(|x| !x.is_finite()) {
                return None;
            }
            basis.push((i, w, [p[0], p[1], p[2]]));
        }
        (basis.len() >= 4).then_some(Pose { basis })
    }

    /// `pts`：每点 x、y（0–1，占画面的比例）、z（与 x 同尺度）。`aspect` = 宽 / 高。
    pub fn solve(&self, pts: &[V3], aspect: f64) -> Head {
        let (h, w) = (2.0 * TAN, 2.0 * TAN * aspect);
        let mean = pts.iter().map(|p| p[2] * w).sum::<f64>() / pts.len() as f64;
        let near: Vec<V3> = self.basis.iter().map(|b| pts[b.0]).map(|p| [(p[0] - 0.5) * w, (0.5 - p[1]) * h, p[2] * w]).collect();
        let first = self.fit(&near.iter().map(|p| [p[0], p[1], -p[2]]).collect::<Vec<_>>()).s;
        let metric = |s: f64| -> Vec<V3> {
            near.iter()
                .map(|p| {
                    let z = (p[2] - mean + 1.0) / s;
                    [p[0] * z, p[1] * z, -z]
                })
                .collect()
        };
        let second = self.fit(&metric(first)).s;
        let f = self.fit(&metric(first * second));
        let r = f.r;
        Head {
            yaw: r[0][2].atan2(r[2][2]).to_degrees(),
            pitch: (-r[1][2]).atan2(r[0][2].hypot(r[2][2])).to_degrees(),
            roll: r[1][0].atan2(r[1][1]).to_degrees(),
            at: f.t,
        }
    }

    /// 标准脸怎样旋转、缩放、平移，才最接近 `to`（加权最小二乘）。
    fn fit(&self, to: &[V3]) -> Fit {
        let total: f64 = self.basis.iter().map(|b| b.1).sum();
        let (mut ca, mut cb) = ([0.0; 3], [0.0; 3]);
        for ((_, w, a), b) in self.basis.iter().zip(to) {
            for i in 0..3 {
                ca[i] += w * a[i] / total;
                cb[i] += w * b[i] / total;
            }
        }
        // m[i][j] = Σ w·a_i·b_j
        let (mut m, mut size) = ([[0.0; 3]; 3], 0.0);
        for ((_, w, a), b) in self.basis.iter().zip(to) {
            for i in 0..3 {
                size += w * (a[i] - ca[i]).powi(2);
                for j in 0..3 {
                    m[i][j] += w * (a[i] - ca[i]) * (b[j] - cb[j]);
                }
            }
        }
        let r = rotation(&m);
        let s = (0..3).flat_map(|i| (0..3).map(move |j| (i, j))).map(|(i, j)| r[j][i] * m[i][j]).sum::<f64>() / size;
        let t = std::array::from_fn(|i| cb[i] - s * (0..3).map(|j| r[i][j] * ca[j]).sum::<f64>());
        Fit { r, s, t }
    }
}

/// Horn 四元数法：4×4 对称矩阵最大特征值对应的向量就是最佳旋转。
fn rotation(m: &[V3; 3]) -> [V3; 3] {
    let [[xx, xy, xz], [yx, yy, yz], [zx, zy, zz]] = *m;
    let mut n = [
        [xx + yy + zz, yz - zy, zx - xz, xy - yx],
        [yz - zy, xx - yy - zz, xy + yx, zx + xz],
        [zx - xz, xy + yx, yy - xx - zz, yz + zy],
        [xy - yx, zx + xz, yz + zy, zz - xx - yy],
    ];
    let mut v = [[0.0; 4]; 4];
    (0..4).for_each(|i| v[i][i] = 1.0);
    // Jacobi 迭代
    for _ in 0..30 {
        for p in 0..3 {
            for q in p + 1..4 {
                if n[p][q].abs() < 1e-300 {
                    continue;
                }
                let th = (n[q][q] - n[p][p]) / (2.0 * n[p][q]);
                let t = th.signum() / (th.abs() + th.hypot(1.0));
                let c = 1.0 / t.hypot(1.0);
                let s = t * c;
                for k in 0..4 {
                    let (a, b) = (n[k][p], n[k][q]);
                    (n[k][p], n[k][q]) = (c * a - s * b, s * a + c * b);
                }
                for k in 0..4 {
                    let (a, b) = (n[p][k], n[q][k]);
                    (n[p][k], n[q][k]) = (c * a - s * b, s * a + c * b);
                    let (a, b) = (v[k][p], v[k][q]);
                    (v[k][p], v[k][q]) = (c * a - s * b, s * a + c * b);
                }
            }
        }
    }
    let k = (0..4).max_by(|a, b| n[*a][*a].total_cmp(&n[*b][*b])).unwrap();
    let [w, x, y, z] = [v[0][k], v[1][k], v[2][k], v[3][k]];
    [
        [1.0 - 2.0 * (y * y + z * z), 2.0 * (x * y - w * z), 2.0 * (x * z + w * y)],
        [2.0 * (x * y + w * z), 1.0 - 2.0 * (x * x + z * z), 2.0 * (y * z - w * x)],
        [2.0 * (x * z - w * y), 2.0 * (y * z + w * x), 1.0 - 2.0 * (x * x + y * y)],
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试自己写死，不引用产品的 TAN。
    const TAN: f64 = 0.612_800_788_139_931_7;

    const META: &[u8] = include_bytes!("../../assets/gaze/geometry_pipeline_metadata_landmarks.binarypb");

    /// 标准脸的 468 个顶点（厘米）
    fn canonical() -> Vec<V3> {
        let (verts, _) = parse(META).expect("元数据");
        let v: Vec<V3> = verts.chunks_exact(5).map(|c| [c[0], c[1], c[2]]).collect();
        assert_eq!(v.len(), 468);
        v
    }

    fn mul(a: [V3; 3], b: [V3; 3]) -> [V3; 3] {
        std::array::from_fn(|i| std::array::from_fn(|j| (0..3).map(|k| a[i][k] * b[k][j]).sum()))
    }

    /// R = Ry·Rx·Rz
    fn rot(yaw: f64, pitch: f64, roll: f64) -> [V3; 3] {
        let (a, b, c) = (yaw.to_radians(), pitch.to_radians(), roll.to_radians());
        let (sa, ca) = a.sin_cos();
        let (sb, cb) = b.sin_cos();
        let (sc, cc) = c.sin_cos();
        let ry = [[ca, 0.0, sa], [0.0, 1.0, 0.0], [-sa, 0.0, ca]];
        let rx = [[1.0, 0.0, 0.0], [0.0, cb, -sb], [0.0, sb, cb]];
        let rz = [[cc, -sc, 0.0], [sc, cc, 0.0], [0.0, 0.0, 1.0]];
        mul(mul(ry, rx), rz)
    }

    fn apply(r: &[V3; 3], v: V3) -> V3 {
        std::array::from_fn(|i| (0..3).map(|j| r[i][j] * v[j]).sum())
    }

    /// 已知角度的标准脸投影成 478 个点，solve 应当算回来
    #[test]
    fn pose_recovers_known_heads() {
        let v = canonical();
        let pose = Pose::load(META).expect("元数据");
        let aspect = 4.0 / 3.0;
        let (h, w) = (2.0 * TAN, 2.0 * TAN * aspect);
        for yaw in [-45.0, -20.0, 15.0, 45.0] {
            for pitch in [-25.0, 10.0, 25.0] {
                for roll in [-20.0, 12.0] {
                    for at in [
                        [0.0, 0.0, -60.0],
                        [18.0, -10.0, -55.0],
                        [-22.0, 11.0, -70.0],
                        [40.0, -26.0, -60.0],
                        [-40.0, -26.0, -60.0],
                        [40.0, 26.0, -60.0],
                        [-40.0, 26.0, -60.0],
                    ] {
                        let r = rot(yaw, pitch, roll);
                        let x: Vec<V3> = v
                            .iter()
                            .map(|p| {
                                let q = apply(&r, *p);
                                [q[0] + at[0], q[1] + at[1], q[2] + at[2]]
                            })
                            .collect();
                        let d: Vec<f64> = x.iter().map(|p| -p[2]).collect();
                        let s = 1.0 / (d.iter().sum::<f64>() / d.len() as f64);
                        let mut pts: Vec<V3> = x
                            .iter()
                            .zip(&d)
                            .map(|(p, dd)| [p[0] / dd / w + 0.5, 0.5 - p[1] / dd / h, (dd * s - 1.0) / w])
                            .collect();
                        pts.resize(478, [0.5, 0.5, 0.0]);
                        let head = pose.solve(&pts, aspect);
                        assert!((head.yaw - yaw).abs() < 0.05, "{yaw} {pitch} {roll} {at:?}：yaw {}", head.yaw);
                        assert!((head.pitch - pitch).abs() < 0.05, "{yaw} {pitch} {roll} {at:?}：pitch {}", head.pitch);
                        assert!((head.roll - roll).abs() < 0.05, "{yaw} {pitch} {roll} {at:?}：roll {}", head.roll);
                        for i in 0..3 {
                            assert!((head.at[i] - at[i]).abs() < 0.05, "{yaw} {pitch} {roll} {at:?}：at {:?}", head.at);
                        }
                    }
                }
            }
        }
    }

    /// 坐在摄像头侧面、脸朝前时，加到一半的方位角正好补上
    #[test]
    fn sitting_to_the_side_adds_half_the_bearing() {
        let at = |x: f64, yaw: f64| Head { yaw, pitch: 3.0, roll: 0.0, at: [x, 0.0, -60.0] };
        assert!((at(20.0, 0.0).facing().0 - 9.217).abs() < 0.01, "{}", at(20.0, 0.0).facing().0);
        assert!((at(-20.0, 0.0).facing().0 + 9.217).abs() < 0.01, "{}", at(-20.0, 0.0).facing().0);
        assert_eq!(at(20.0, 0.0).facing().1, 3.0);
        assert!((at(0.0, 7.0).facing().0 - 7.0).abs() < 0.01, "{}", at(0.0, 7.0).facing().0);
    }
}
