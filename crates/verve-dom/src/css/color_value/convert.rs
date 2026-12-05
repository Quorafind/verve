//! Conversions between the colour spaces: each space to CIE XYZ through its transfer
//! function and matrix, OKLab through its LMS matrices, HSL and HWB through sRGB.

use super::Space;

type Matrix = [[f64; 3]; 3];

fn multiply(m: &Matrix, [a, b, c]: [f64; 3]) -> [f64; 3] {
    [
        m[0][0] * a + m[0][1] * b + m[0][2] * c,
        m[1][0] * a + m[1][1] * b + m[1][2] * c,
        m[2][0] * a + m[2][1] * b + m[2][2] * c,
    ]
}

const SRGB_TO_XYZ: Matrix = [
    [506_752. / 1_228_815., 87_881. / 245_763., 12_673. / 70_218.],
    [87_098. / 409_605., 175_762. / 245_763., 12_673. / 175_545.],
    [
        7_918. / 409_605.,
        87_881. / 737_289.,
        1_001_167. / 1_053_270.,
    ],
];
const XYZ_TO_SRGB: Matrix = [
    [12_831. / 3_959., -329. / 214., -1_974. / 3_959.],
    [
        -851_781. / 878_810.,
        1_648_619. / 878_810.,
        36_519. / 878_810.,
    ],
    [705. / 12_673., -2_585. / 12_673., 705. / 667.],
];
const P3_TO_XYZ: Matrix = [
    [
        608_311. / 1_250_200.,
        189_793. / 714_400.,
        198_249. / 1_000_160.,
    ],
    [
        35_783. / 156_275.,
        247_089. / 357_200.,
        198_249. / 2_500_400.,
    ],
    [0., 32_229. / 714_400., 5_220_557. / 5_000_800.],
];
const XYZ_TO_P3: Matrix = [
    [
        446_124. / 178_915.,
        -333_277. / 357_830.,
        -72_051. / 178_915.,
    ],
    [-14_852. / 17_905., 63_121. / 35_810., 423. / 17_905.],
    [11_844. / 330_415., -50_337. / 660_830., 316_169. / 330_415.],
];
const A98_TO_XYZ: Matrix = [
    [
        573_536. / 994_567.,
        263_643. / 1_420_810.,
        187_206. / 994_567.,
    ],
    [
        591_459. / 1_989_134.,
        6_239_551. / 9_945_670.,
        374_412. / 4_972_835.,
    ],
    [
        53_769. / 1_989_134.,
        351_524. / 4_972_835.,
        4_929_758. / 4_972_835.,
    ],
];
const XYZ_TO_A98: Matrix = [
    [
        1_829_569. / 896_150.,
        -506_331. / 896_150.,
        -308_931. / 896_150.,
    ],
    [
        -851_781. / 878_810.,
        1_648_619. / 878_810.,
        36_519. / 878_810.,
    ],
    [
        16_779. / 1_248_040.,
        -147_721. / 1_248_040.,
        1_266_979. / 1_248_040.,
    ],
];
const PROPHOTO_TO_XYZ50: Matrix = [
    [
        0.797_766_644_900_642_3,
        0.135_181_297_400_533_08,
        0.031_347_734_128_392_2,
    ],
    [
        0.288_074_828_819_401_3,
        0.711_835_234_241_873,
        0.000_089_936_938_725_64,
    ],
    [0., 0., 0.825_104_602_510_460_2],
];
const XYZ50_TO_PROPHOTO: Matrix = [
    [
        1.345_786_881_647_158_3,
        -0.255_572_087_379_794_64,
        -0.051_101_864_975_545_26,
    ],
    [
        -0.544_630_705_124_901_9,
        1.508_247_742_845_146_8,
        0.020_527_447_436_421_39,
    ],
    [0., 0., 1.211_967_545_638_945_2],
];
const REC2020_TO_XYZ: Matrix = [
    [
        63_426_534. / 99_577_255.,
        20_160_776. / 139_408_157.,
        47_086_771. / 278_816_314.,
    ],
    [
        26_158_966. / 99_577_255.,
        472_592_308. / 697_040_785.,
        8_267_143. / 139_408_157.,
    ],
    [0., 19_567_812. / 697_040_785., 295_819_943. / 278_816_314.],
];
const XYZ_TO_REC2020: Matrix = [
    [
        30_757_411. / 17_917_100.,
        -6_372_589. / 17_917_100.,
        -4_539_589. / 17_917_100.,
    ],
    [
        -19_765_991. / 29_648_200.,
        47_925_759. / 29_648_200.,
        467_509. / 29_648_200.,
    ],
    [
        792_561. / 44_930_125.,
        -1_921_689. / 44_930_125.,
        42_328_811. / 44_930_125.,
    ],
];
const D65_TO_D50: Matrix = [
    [
        1.047_929_792_544_996_9,
        0.022_946_870_601_609_652,
        -0.050_192_266_289_205_24,
    ],
    [
        0.029_627_808_770_055_99,
        0.990_434_426_753_879_9,
        -0.017_073_799_063_418_826,
    ],
    [
        -0.009_243_040_646_204_504,
        0.015_055_191_490_298_152,
        0.751_874_281_428_137_1,
    ],
];
const D50_TO_D65: Matrix = [
    [
        0.955_473_421_488_075,
        -0.023_098_454_948_764_71,
        0.063_259_243_200_570_72,
    ],
    [
        -0.028_369_709_333_863_7,
        1.009_995_398_081_304_1,
        0.021_041_441_191_917_323,
    ],
    [
        0.012_314_014_864_481_998,
        -0.020_507_649_298_898_964,
        1.330_365_926_242_124,
    ],
];
const XYZ_TO_LMS: Matrix = [
    [
        0.819_022_437_996_703,
        0.361_906_260_052_890_4,
        -0.128_873_781_520_987_9,
    ],
    [
        0.032_983_653_932_388_5,
        0.929_286_861_586_343_4,
        0.036_144_666_350_642_4,
    ],
    [
        0.048_177_189_359_624_2,
        0.264_239_531_752_730_8,
        0.633_547_828_469_430_9,
    ],
];
const LMS_TO_OKLAB: Matrix = [
    [
        0.210_454_268_309_314,
        0.793_617_774_702_305_4,
        -0.004_072_043_011_619_3,
    ],
    [
        1.977_998_532_431_168_4,
        -2.428_592_242_048_58,
        0.450_593_709_617_411,
    ],
    [
        0.025_904_042_465_547_8,
        0.782_771_712_457_529_6,
        -0.808_675_754_923_077_4,
    ],
];
const OKLAB_TO_LMS: Matrix = [
    [1., 0.396_337_777_376_174_9, 0.215_803_757_309_913_6],
    [1., -0.105_561_345_815_658_6, -0.063_854_172_825_813_3],
    [1., -0.089_484_177_529_811_9, -1.291_485_548_019_409_2],
];
const LMS_TO_XYZ: Matrix = [
    [
        1.226_879_875_845_924_3,
        -0.557_814_994_460_217_1,
        0.281_391_045_665_964_7,
    ],
    [
        -0.040_575_745_214_800_8,
        1.112_286_803_280_317,
        -0.071_711_058_065_516_4,
    ],
    [
        -0.076_372_936_674_660_1,
        -0.421_493_332_402_243_2,
        1.586_924_019_836_781_6,
    ],
];
/// The D50 white, the reference white of Lab.
const D50_WHITE: [f64; 3] = [0.3457 / 0.3585, 1., (1. - 0.3457 - 0.3585) / 0.3585];

fn sign_pow(v: f64, power: f64) -> f64 {
    v.signum() * v.abs().powf(power)
}

pub(super) fn srgb_to_linear(c: [f64; 3]) -> [f64; 3] {
    c.map(|v| {
        if v.abs() <= 0.04045 {
            v / 12.92
        } else {
            v.signum() * ((v.abs() + 0.055) / 1.055).powf(2.4)
        }
    })
}

fn linear_to_srgb(c: [f64; 3]) -> [f64; 3] {
    c.map(|v| {
        if v.abs() > 0.003_130_8 {
            v.signum() * (1.055 * v.abs().powf(1. / 2.4) - 0.055)
        } else {
            12.92 * v
        }
    })
}

/// Rec. 2020 as CSS Color 4 has it: a plain power of 2.4 (BT.1886), each way.
fn rec2020_to_linear(c: [f64; 3]) -> [f64; 3] {
    c.map(|v| sign_pow(v, 2.4))
}

fn linear_to_rec2020(c: [f64; 3]) -> [f64; 3] {
    c.map(|v| sign_pow(v, 1. / 2.4))
}

fn prophoto_to_linear(c: [f64; 3]) -> [f64; 3] {
    c.map(|v| {
        if v.abs() <= 16. / 512. {
            v / 16.
        } else {
            sign_pow(v, 1.8)
        }
    })
}

fn linear_to_prophoto(c: [f64; 3]) -> [f64; 3] {
    c.map(|v| {
        if v.abs() >= 1. / 512. {
            sign_pow(v, 1. / 1.8)
        } else {
            16. * v
        }
    })
}

fn lab_to_xyz50([l, a, b]: [f64; 3]) -> [f64; 3] {
    const KAPPA: f64 = 24_389. / 27.;
    const EPSILON: f64 = 216. / 24_389.;
    let f1 = (l + 16.) / 116.;
    let f0 = a / 500. + f1;
    let f2 = f1 - b / 200.;
    let x = if f0.powi(3) > EPSILON {
        f0.powi(3)
    } else {
        (116. * f0 - 16.) / KAPPA
    };
    let y = if l > KAPPA * EPSILON {
        ((l + 16.) / 116.).powi(3)
    } else {
        l / KAPPA
    };
    let z = if f2.powi(3) > EPSILON {
        f2.powi(3)
    } else {
        (116. * f2 - 16.) / KAPPA
    };
    [x * D50_WHITE[0], y * D50_WHITE[1], z * D50_WHITE[2]]
}

fn xyz50_to_lab(xyz: [f64; 3]) -> [f64; 3] {
    const KAPPA: f64 = 24_389. / 27.;
    const EPSILON: f64 = 216. / 24_389.;
    let f = |v: f64| {
        if v > EPSILON {
            v.cbrt()
        } else {
            (KAPPA * v + 16.) / 116.
        }
    };
    let [x, y, z] = [
        f(xyz[0] / D50_WHITE[0]),
        f(xyz[1] / D50_WHITE[1]),
        f(xyz[2] / D50_WHITE[2]),
    ];
    [116. * y - 16., 500. * (x - y), 200. * (y - z)]
}

fn polar_to_rect([l, c, h]: [f64; 3]) -> [f64; 3] {
    let radians = h.to_radians();
    [l, c * radians.cos(), c * radians.sin()]
}

fn rect_to_polar([l, a, b]: [f64; 3]) -> [f64; 3] {
    let c = a.hypot(b);
    let h = b.atan2(a).to_degrees().rem_euclid(360.);
    [l, c, h]
}

fn oklab_to_xyz(lab: [f64; 3]) -> [f64; 3] {
    let lms = multiply(&OKLAB_TO_LMS, lab).map(|v| v * v * v);
    multiply(&LMS_TO_XYZ, lms)
}

fn xyz_to_oklab(xyz: [f64; 3]) -> [f64; 3] {
    let lms = multiply(&XYZ_TO_LMS, xyz).map(f64::cbrt);
    multiply(&LMS_TO_OKLAB, lms)
}

/// HSL (hue in degrees, saturation and lightness in percent) to sRGB.
fn hsl_to_srgb([h, s, l]: [f64; 3]) -> [f64; 3] {
    let (h, s, l) = (h.rem_euclid(360.), s / 100., l / 100.);
    let f = |n: f64| {
        let k = (n + h / 30.) % 12.;
        let a = s * l.min(1. - l);
        l - a * (k - 3.).min(9. - k).clamp(-1., 1.)
    };
    [f(0.), f(8.), f(4.)]
}

/// The hue of red, green and blue, in degrees.
fn rgb_hue([r, g, b]: [f64; 3]) -> f64 {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    if d == 0. {
        return 0.;
    }
    let hue = if max == r {
        (g - b) / d + if g < b { 6. } else { 0. }
    } else if max == g {
        (b - r) / d + 2.
    } else {
        (r - g) / d + 4.
    };
    (hue * 60.).rem_euclid(360.)
}

fn srgb_to_hsl([r, g, b]: [f64; 3]) -> [f64; 3] {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let mut hue = rgb_hue([r, g, b]);
    let light = (min + max) / 2.;
    let d = max - min;
    let mut sat = if d == 0. || light == 0. || light == 1. {
        0.
    } else {
        (max - light) / light.min(1. - light)
    };
    // A negative saturation (out of gamut) is the opposite hue with a positive one.
    if sat < 0. {
        hue += 180.;
        sat = sat.abs();
    }
    [hue.rem_euclid(360.), sat * 100., light * 100.]
}

fn hwb_to_srgb([h, w, b]: [f64; 3]) -> [f64; 3] {
    if w + b >= 100. {
        let grey = w / (w + b);
        return [grey; 3];
    }
    // In percent, so that `hwb(120 30% 50%)` comes to exactly half.
    hsl_to_srgb([h, 100., 50.]).map(|v| (v * (100. - w - b) + w) / 100.)
}

fn srgb_to_hwb(rgb: [f64; 3]) -> [f64; 3] {
    let white = rgb[0].min(rgb[1]).min(rgb[2]);
    let black = 1. - rgb[0].max(rgb[1]).max(rgb[2]);
    [rgb_hue(rgb), white * 100., black * 100.]
}

/// A colour's channels in CIE XYZ, D65.
fn to_xyz(space: Space, c: [f64; 3]) -> [f64; 3] {
    match space {
        Space::Srgb => multiply(&SRGB_TO_XYZ, srgb_to_linear(c)),
        Space::SrgbLinear => multiply(&SRGB_TO_XYZ, c),
        Space::DisplayP3 => multiply(&P3_TO_XYZ, srgb_to_linear(c)),
        Space::DisplayP3Linear => multiply(&P3_TO_XYZ, c),
        Space::A98Rgb => multiply(&A98_TO_XYZ, c.map(|v| sign_pow(v, 563. / 256.))),
        Space::ProphotoRgb => multiply(
            &D50_TO_D65,
            multiply(&PROPHOTO_TO_XYZ50, prophoto_to_linear(c)),
        ),
        Space::Rec2020 => multiply(&REC2020_TO_XYZ, rec2020_to_linear(c)),
        Space::XyzD50 => multiply(&D50_TO_D65, c),
        Space::XyzD65 => c,
        Space::Lab => multiply(&D50_TO_D65, lab_to_xyz50(c)),
        Space::Lch => multiply(&D50_TO_D65, lab_to_xyz50(polar_to_rect(c))),
        Space::Oklab => oklab_to_xyz(c),
        Space::Oklch => oklab_to_xyz(polar_to_rect(c)),
        Space::Hsl => to_xyz(Space::Srgb, hsl_to_srgb(c)),
        Space::Hwb => to_xyz(Space::Srgb, hwb_to_srgb(c)),
    }
}

fn from_xyz(space: Space, xyz: [f64; 3]) -> [f64; 3] {
    match space {
        Space::Srgb => linear_to_srgb(multiply(&XYZ_TO_SRGB, xyz)),
        Space::SrgbLinear => multiply(&XYZ_TO_SRGB, xyz),
        Space::DisplayP3 => linear_to_srgb(multiply(&XYZ_TO_P3, xyz)),
        Space::DisplayP3Linear => multiply(&XYZ_TO_P3, xyz),
        Space::A98Rgb => multiply(&XYZ_TO_A98, xyz).map(|v| sign_pow(v, 256. / 563.)),
        Space::ProphotoRgb => {
            linear_to_prophoto(multiply(&XYZ50_TO_PROPHOTO, multiply(&D65_TO_D50, xyz)))
        }
        Space::Rec2020 => linear_to_rec2020(multiply(&XYZ_TO_REC2020, xyz)),
        Space::XyzD50 => multiply(&D65_TO_D50, xyz),
        Space::XyzD65 => xyz,
        Space::Lab => xyz50_to_lab(multiply(&D65_TO_D50, xyz)),
        Space::Lch => rect_to_polar(xyz50_to_lab(multiply(&D65_TO_D50, xyz))),
        Space::Oklab => xyz_to_oklab(xyz),
        Space::Oklch => rect_to_polar(xyz_to_oklab(xyz)),
        Space::Hsl => srgb_to_hsl(from_xyz(Space::Srgb, xyz)),
        Space::Hwb => srgb_to_hwb(from_xyz(Space::Srgb, xyz)),
    }
}

/// Channels from one space to another; sRGB, HSL and HWB among themselves without XYZ.
pub(super) fn convert(from: Space, to: Space, c: [f64; 3]) -> [f64; 3] {
    if from == to {
        return c;
    }
    let srgb_family = |s: Space| matches!(s, Space::Srgb | Space::Hsl | Space::Hwb);
    if srgb_family(from) && srgb_family(to) {
        let rgb = match from {
            Space::Hsl => hsl_to_srgb(c),
            Space::Hwb => hwb_to_srgb(c),
            _ => c,
        };
        return match to {
            Space::Hsl => srgb_to_hsl(rgb),
            Space::Hwb => srgb_to_hwb(rgb),
            _ => rgb,
        };
    }
    if matches!(from, Space::Lab | Space::Lch) && matches!(to, Space::Lab | Space::Lch) {
        return if to == Space::Lch {
            rect_to_polar(c)
        } else {
            polar_to_rect(c)
        };
    }
    if matches!(from, Space::Oklab | Space::Oklch) && matches!(to, Space::Oklab | Space::Oklch) {
        return if to == Space::Oklch {
            rect_to_polar(c)
        } else {
            polar_to_rect(c)
        };
    }
    from_xyz(to, to_xyz(from, c))
}
