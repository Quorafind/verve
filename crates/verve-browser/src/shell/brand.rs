//! 两个原生窗口都使用设计稿里的 SVG。静态 SVG 光栅器不会执行 SMIL，
//! 因此按加载图标原有的路径关键帧采样，同步插值红点的位置和半径。
use std::sync::LazyLock;
use std::time::Duration;

const LOADING: &str = include_str!("../../../../assets/verve-icons/verve-loading.svg");
/// 侧栏最大为 22 个逻辑像素，保留三倍分辨率。
pub const SIDE: u32 = 66;
pub const FRAME_TIME: Duration = Duration::from_millis(25);
pub const FRAME_COUNT: usize = 48;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Logo {
    App,
    Black,
    White,
    Loading,
}

impl Logo {
    pub fn mark(dark: bool) -> Self {
        if dark { Self::White } else { Self::Black }
    }

    pub fn for_load(loading: bool, reduced: bool) -> Self {
        if loading && !reduced {
            Self::Loading
        } else {
            Self::App
        }
    }

    /// 返回非预乘 BGRA。由宿主缓存原生图片，避免绘制过程中重复解析或转换。
    pub fn bgra(self, index: usize) -> Vec<u8> {
        let svg = match self {
            Self::App => {
                include_bytes!("../../../../assets/verve-icons/verve-shape-squircle.svg").as_slice()
            }
            Self::Black => {
                include_bytes!("../../../../assets/verve-icons/verve-bw-mark-black.svg").as_slice()
            }
            Self::White => {
                include_bytes!("../../../../assets/verve-icons/verve-bw-mark-white.svg").as_slice()
            }
            Self::Loading => FRAMES[index % FRAME_COUNT].as_bytes(),
        };
        verve_layout::rasterize_svg(svg, SIDE, SIDE).expect("valid bundled Verve icon")
    }
}

static FRAMES: LazyLock<Vec<String>> = LazyLock::new(|| {
    let doc = roxmltree::Document::parse(LOADING).expect("valid loading SVG");
    let mut frames = vec![LOADING.to_owned(); FRAME_COUNT];
    let mut edits = Vec::new();
    for track in doc
        .descendants()
        .filter(|node| node.has_tag_name("animate"))
    {
        let attr = track.attribute("attributeName").unwrap();
        let target = track
            .parent_element()
            .unwrap()
            .attribute_node(attr)
            .unwrap();
        let times: Vec<f32> = track
            .attribute("keyTimes")
            .unwrap()
            .split(';')
            .map(|s| s.parse().unwrap())
            .collect();
        let values: Vec<&str> = track.attribute("values").unwrap().split(';').collect();
        assert_eq!(times.len(), values.len());
        let samples = if attr == "d" {
            // 最后一个点是循环起点，丢掉重复帧。
            assert_eq!(values.len(), FRAME_COUNT + 1);
            values[..FRAME_COUNT]
                .iter()
                .map(|v| (*v).to_owned())
                .collect()
        } else {
            let numbers: Vec<f32> = values.iter().map(|s| s.parse().unwrap()).collect();
            (0..FRAME_COUNT)
                .map(|i| {
                    let t = i as f32 / FRAME_COUNT as f32;
                    let b = times.partition_point(|&key| key <= t);
                    let a = b - 1;
                    let mix = (t - times[a]) / (times[b] - times[a]);
                    (numbers[a] + mix * (numbers[b] - numbers[a])).to_string()
                })
                .collect()
        };
        edits.push((target.range_value(), Some(samples)));
        edits.push((track.range(), None));
    }
    // 按原文件字节范围从后往前替换，移除动画节点，保留原始渐变和几何结构。
    edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    for (range, values) in edits {
        for (i, frame) in frames.iter_mut().enumerate() {
            frame.replace_range(
                range.clone(),
                values.as_ref().map_or("", |v: &Vec<String>| &v[i]),
            );
        }
    }
    frames
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loader_uses_the_supplied_motion_and_loops_without_an_extra_hold() {
        let doc = roxmltree::Document::parse(LOADING).unwrap();
        let duration = FRAME_TIME * FRAME_COUNT as u32;
        for track in doc
            .descendants()
            .filter(|node| node.has_tag_name("animate"))
        {
            assert_eq!(
                track.attribute("dur").unwrap(),
                format!("{}s", duration.as_secs_f32())
            );
            if track.attribute("attributeName") == Some("d") {
                for (i, time) in track.attribute("keyTimes").unwrap().split(';').enumerate() {
                    assert!(
                        (time.parse::<f32>().unwrap() - i as f32 / FRAME_COUNT as f32).abs()
                            < 0.00001
                    );
                }
            }
        }
        assert!(FRAMES.iter().all(|s| !s.contains("<animate")));
        let start = Logo::Loading.bgra(0);
        assert_eq!(Logo::Loading.bgra(FRAME_COUNT), start);
        assert_ne!(Logo::Loading.bgra(16), start);
        assert_eq!(Logo::for_load(true, true), Logo::App);
        assert_eq!(Logo::for_load(false, false), Logo::App);
    }

    #[test]
    fn marks_have_matching_silhouettes_and_the_icon_is_transparent_at_corners() {
        let light = Logo::mark(false).bgra(0);
        let dark = Logo::mark(true).bgra(0);
        assert_ne!(light, dark);
        assert!(
            light
                .iter()
                .skip(3)
                .step_by(4)
                .eq(dark.iter().skip(3).step_by(4))
        );
        let app = Logo::App.bgra(0);
        assert_eq!(app[3], 0);
        assert!(app.as_chunks::<4>().0.contains(&[0x33, 0x4b, 0xff, 0xff]));
    }
}
