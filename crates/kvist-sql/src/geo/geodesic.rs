//! The shortest distance between two points on the WGS 84 spheroid, to about 15 nanometers.
//!
//! This is the inverse problem from C. F. F. Karney, "Algorithms for geodesics" (2013), with the
//! series and the names of its implementation in GeographicLib (MIT), which PostGIS uses too.
//! Unlike the formulas of Vincenty, it also works for points on opposite sides of the globe.

use std::f64::consts::PI;
use std::sync::LazyLock;

use super::Coord;
use super::predicates::two_sum;

/// The radius at the equator in meters, and the flattening.
const A: f64 = 6_378_137.0;
const F: f64 = 1.0 / 298.257_223_563;
const F1: f64 = 1.0 - F;
/// The radius at the poles.
const B: f64 = A * F1;
/// The third flattening, and the square of the second eccentricity.
const N: f64 = F / (2.0 - F);
const EP2: f64 = F * (2.0 - F) / (F1 * F1);

const TINY: f64 = 1.491_668_146_240_041_3e-154;
const TOL0: f64 = f64::EPSILON;
const TOL1: f64 = 200.0 * TOL0;
/// The square root of `TOL0`.
const TOL2: f64 = 1.490_116_119_384_765_6e-8;
const NEWTON_STEPS: usize = 20;
const MAX_STEPS: usize = NEWTON_STEPS + 53 + 10;

/// Coefficients 1 to 6 of a series of sines. The first item is not used.
type Series = [f64; 7];

struct Coefficients {
    a3: [f64; 6],
    c3: [f64; 15],
}

static COEFFICIENTS: LazyLock<Coefficients> = LazyLock::new(|| {
    // Each row is a polynomial of `N`, highest power first, and then its divisor.
    let a3: [&[f64]; 6] = [
        &[-3.0, 128.0],
        &[-2.0, -3.0, 64.0],
        &[-1.0, -3.0, -1.0, 16.0],
        &[3.0, -1.0, -2.0, 8.0],
        &[1.0, -1.0, 2.0],
        &[1.0, 1.0],
    ];
    let c3: [&[f64]; 15] = [
        &[3.0, 128.0],
        &[2.0, 5.0, 128.0],
        &[-1.0, 3.0, 3.0, 64.0],
        &[-1.0, 0.0, 1.0, 8.0],
        &[-1.0, 1.0, 4.0],
        &[5.0, 256.0],
        &[1.0, 3.0, 128.0],
        &[-3.0, -2.0, 3.0, 64.0],
        &[1.0, -3.0, 2.0, 32.0],
        &[7.0, 512.0],
        &[-10.0, 9.0, 384.0],
        &[5.0, -9.0, 5.0, 192.0],
        &[7.0, 512.0],
        &[-14.0, 7.0, 512.0],
        &[21.0, 2560.0],
    ];
    Coefficients {
        a3: a3.map(|row| divided_polynomial(row, N)),
        c3: c3.map(|row| divided_polynomial(row, N)),
    }
});

/// In meters.
pub(super) fn distance(p1: Coord, p2: Coord) -> f64 {
    // The difference in longitude is `lon12` plus a tiny rest.
    let (mut lon12, mut rest) = two_sum(p2.x, -p1.x);
    if lon12 < 0.0 {
        (lon12, rest) = (-lon12, -rest);
    }
    while lon12 > 180.0 {
        let (turned, more) = two_sum(lon12, -360.0);
        (lon12, rest) = (
            turned.abs(),
            if turned < 0.0 {
                -more - rest
            } else {
                more + rest
            },
        );
    }
    let lam12 = (lon12 + rest).to_radians();
    // What is missing to the opposite meridian.
    let lon12s = (180.0 - lon12) - rest;
    let (slam12, clam12) = if lon12 > 90.0 {
        let (sin, cos) = sin_cos_degrees(lon12s);
        (sin, -cos)
    } else {
        sin_cos_degrees(lon12 + rest)
    };

    // Point 1 is the one furthest from the equator, and is moved to the south.
    let (mut lat1, mut lat2) = (p1.y, p2.y);
    if lat1.abs() < lat2.abs() {
        std::mem::swap(&mut lat1, &mut lat2);
    }
    if lat1 > 0.0 {
        (lat1, lat2) = (-lat1, -lat2);
    }
    let reduced = |lat: f64| {
        let (sin, cos) = sin_cos_degrees(lat);
        let (sin, cos) = normalized(F1 * sin, cos);
        (sin, cos.max(TINY))
    };
    let (sbet1, cbet1) = reduced(lat1);
    let (mut sbet2, mut cbet2) = reduced(lat2);
    if cbet1 < -sbet1 {
        if cbet2 == cbet1 {
            sbet2 = sbet1.copysign(sbet2);
        }
    } else if sbet2.abs() == -sbet1 {
        cbet2 = cbet1;
    }
    let dn1 = (1.0 + EP2 * sbet1 * sbet1).sqrt();
    let dn2 = (1.0 + EP2 * sbet2 * sbet2).sqrt();
    let ends = Ends {
        sbet1,
        cbet1,
        dn1,
        sbet2,
        cbet2,
        dn2,
    };

    if lat1 == -90.0 || slam12 == 0.0 {
        // Along a meridian.
        let (ssig1, csig1) = (sbet1, clam12 * cbet1);
        let (ssig2, csig2) = (sbet2, cbet2);
        let sig12 = angle_between(ssig1, csig1, ssig2, csig2);
        let (s12b, m12b) = ends.lengths(N, sig12, (ssig1, csig1), (ssig2, csig2));
        if sig12 < 3.0 * TINY {
            return 0.0;
        }
        if sig12 < 1.0 || m12b >= 0.0 {
            return s12b * B;
        }
    }
    if sbet1 == 0.0 && lon12s >= F * 180.0 {
        // Along the equator.
        return A * lam12;
    }
    match ends.start(lam12, slam12, clam12) {
        Start::Short(meters) => meters,
        Start::Azimuth(salp1, calp1) => ends.solve((slam12, clam12), (salp1, calp1)),
    }
}

/// The sines and cosines of both reduced latitudes.
struct Ends {
    sbet1: f64,
    cbet1: f64,
    dn1: f64,
    sbet2: f64,
    cbet2: f64,
    dn2: f64,
}

enum Start {
    /// The points are so close together that this is the distance.
    Short(f64),
    /// A first guess of the direction at point 1, as sine and cosine.
    Azimuth(f64, f64),
}

/// What a direction at point 1 leads to.
struct Attempt {
    /// How much further than point 2 the longitude is at the latitude of point 2.
    lon_error: f64,
    /// Its derivative.
    slope: f64,
    meters: f64,
}

impl Ends {
    fn start(&self, lam12: f64, slam12: f64, clam12: f64) -> Start {
        let Self {
            sbet1,
            cbet1,
            sbet2,
            cbet2,
            ..
        } = *self;
        let sbet12 = sbet2 * cbet1 - cbet2 * sbet1;
        let cbet12 = cbet2 * cbet1 + sbet2 * sbet1;
        let sbet12a = sbet2 * cbet1 + cbet2 * sbet1;
        let short = cbet12 >= 0.0 && sbet12 < 0.5 && cbet2 * lam12 < 0.5;
        let mut dnm = 1.0;
        let (mut somg12, mut comg12) = (slam12, clam12);
        if short {
            let sbetm2 = (sbet1 + sbet2).powi(2);
            let sbetm2 = sbetm2 / (sbetm2 + (cbet1 + cbet2).powi(2));
            dnm = (1.0 + EP2 * sbetm2).sqrt();
            (somg12, comg12) = (lam12 / (F1 * dnm)).sin_cos();
        }
        let mut salp1 = cbet2 * somg12;
        let mut calp1 = if comg12 >= 0.0 {
            sbet12 + cbet2 * sbet1 * somg12 * somg12 / (1.0 + comg12)
        } else {
            sbet12a - cbet2 * sbet1 * somg12 * somg12 / (1.0 - comg12)
        };
        let ssig12 = salp1.hypot(calp1);
        let csig12 = sbet1 * sbet2 + cbet1 * cbet2 * comg12;
        let max_short = 0.1 * TOL2 / (F.max(0.001) * (1.0 - F / 2.0).min(1.0) / 2.0).sqrt();
        if short && ssig12 < max_short {
            return Start::Short(ssig12.atan2(csig12) * B * dnm);
        }
        if csig12 < 0.0 && ssig12 < 6.0 * N * PI * cbet1 * cbet1 {
            // Almost opposite points.
            let lam12x = (-slam12).atan2(-clam12);
            let eps = expansion_parameter(sbet1 * sbet1 * EP2);
            let lam_scale = F * cbet1 * a3(eps) * PI;
            let bet_scale = lam_scale * cbet1;
            let x = lam12x / lam_scale;
            let y = sbet12a / bet_scale;
            if y > -TOL1 && x > -1.0 - 1000.0 * TOL2 {
                salp1 = (-x).min(1.0);
                calp1 = -(1.0 - salp1 * salp1).sqrt();
            } else {
                let k = astroid(x, y);
                let omg12a = lam_scale * -x * k / (1.0 + k);
                let (somg12, comg12) = (omg12a.sin(), -omg12a.cos());
                salp1 = cbet2 * somg12;
                calp1 = sbet12a - cbet2 * sbet1 * somg12 * somg12 / (1.0 - comg12);
            }
        }
        if salp1 > 0.0 {
            let (salp1, calp1) = normalized(salp1, calp1);
            Start::Azimuth(salp1, calp1)
        } else {
            Start::Azimuth(1.0, 0.0)
        }
    }

    /// Improves the direction at point 1 with Newton's method, or by bisection if that fails.
    fn solve(&self, lam12: (f64, f64), start: (f64, f64)) -> f64 {
        let (mut salp1, mut calp1) = start;
        let (mut salp1a, mut calp1a) = (TINY, 1.0);
        let (mut salp1b, mut calp1b) = (TINY, -1.0);
        let (mut newton_done, mut bisection_done) = (false, false);
        let mut step = 0;
        loop {
            let attempt = self.try_azimuth(salp1, calp1, lam12);
            let v = attempt.lon_error;
            let tolerance = if newton_done { 8.0 * TOL0 } else { TOL0 };
            // Written so that NaN ends it too.
            let wrong = v.abs() >= tolerance;
            if bisection_done || !wrong || step == MAX_STEPS {
                return attempt.meters;
            }
            if v > 0.0 && (step > NEWTON_STEPS || calp1 / salp1 > calp1b / salp1b) {
                (salp1b, calp1b) = (salp1, calp1);
            } else if v < 0.0 && (step > NEWTON_STEPS || calp1 / salp1 < calp1a / salp1a) {
                (salp1a, calp1a) = (salp1, calp1);
            }
            step += 1;
            if step < NEWTON_STEPS && attempt.slope > 0.0 {
                let change = -v / attempt.slope;
                let (sin, cos) = change.sin_cos();
                let turned = salp1 * cos + calp1 * sin;
                if turned > 0.0 && change.abs() < PI {
                    (salp1, calp1) = normalized(turned, calp1 * cos - salp1 * sin);
                    newton_done = v.abs() <= 16.0 * TOL0;
                    continue;
                }
            }
            (salp1, calp1) = normalized((salp1a + salp1b) / 2.0, (calp1a + calp1b) / 2.0);
            newton_done = false;
            bisection_done = (salp1a - salp1).abs() + (calp1a - calp1) < TOL0 * TOL2
                || (salp1 - salp1b).abs() + (calp1 - calp1b) < TOL0 * TOL2;
        }
    }

    fn try_azimuth(&self, salp1: f64, mut calp1: f64, (slam120, clam120): (f64, f64)) -> Attempt {
        let Self {
            sbet1,
            cbet1,
            dn1,
            sbet2,
            cbet2,
            ..
        } = *self;
        if sbet1 == 0.0 && calp1 == 0.0 {
            calp1 = -TINY;
        }
        // The direction where the geodesic crosses the equator.
        let salp0 = salp1 * cbet1;
        let calp0 = calp1.hypot(salp1 * sbet1);
        let (somg1, comg1) = (salp0 * sbet1, calp1 * cbet1);
        let sig1 = normalized(sbet1, comg1);
        let calp2 = if cbet2 != cbet1 || sbet2.abs() != -sbet1 {
            let difference = if cbet1 < -sbet1 {
                (cbet2 - cbet1) * (cbet1 + cbet2)
            } else {
                (sbet1 - sbet2) * (sbet1 + sbet2)
            };
            ((calp1 * cbet1).powi(2) + difference).sqrt() / cbet2
        } else {
            calp1.abs()
        };
        let (somg2, comg2) = (salp0 * sbet2, calp2 * cbet2);
        let sig2 = normalized(sbet2, comg2);
        let sig12 = angle_between(sig1.0, sig1.1, sig2.0, sig2.1);
        let somg12 = (comg1 * somg2 - somg1 * comg2).max(0.0);
        let comg12 = comg1 * comg2 + somg1 * somg2;
        let eta = (somg12 * clam120 - comg12 * slam120).atan2(comg12 * clam120 + somg12 * slam120);
        let eps = expansion_parameter(calp0 * calp0 * EP2);
        let c3 = c3(eps);
        let b312 = sine_series(sig2, &c3, 5) - sine_series(sig1, &c3, 5);
        let (s12b, m12b) = self.lengths(eps, sig12, sig1, sig2);
        Attempt {
            lon_error: eta - F * a3(eps) * salp0 * (sig12 + b312),
            slope: if calp2 == 0.0 {
                -2.0 * F1 * dn1 / sbet1
            } else {
                m12b * F1 / (calp2 * cbet2)
            },
            meters: s12b * B,
        }
    }

    /// The distance and the reduced length, both divided by `B`.
    fn lengths(&self, eps: f64, sig12: f64, sig1: (f64, f64), sig2: (f64, f64)) -> (f64, f64) {
        let eps2 = eps * eps;
        let a1m1 = divided_polynomial(&[1.0, 4.0, 64.0, 0.0, 256.0], eps2);
        let a1m1 = (a1m1 + eps) / (1.0 - eps);
        let a2m1 = divided_polynomial(&[-11.0, -28.0, -192.0, 0.0, 256.0], eps2);
        let a2m1 = (a2m1 - eps) / (1.0 + eps);
        let c1 = powers_series(
            eps,
            [
                &[-1.0, 6.0, -16.0, 32.0],
                &[-9.0, 64.0, -128.0, 2048.0],
                &[9.0, -16.0, 768.0],
                &[3.0, -5.0, 512.0],
                &[-7.0, 1280.0],
                &[-7.0, 2048.0],
            ],
        );
        let c2 = powers_series(
            eps,
            [
                &[1.0, 2.0, 16.0, 32.0],
                &[35.0, 64.0, 384.0, 2048.0],
                &[15.0, 80.0, 768.0],
                &[7.0, 35.0, 512.0],
                &[63.0, 1280.0],
                &[77.0, 2048.0],
            ],
        );
        let b1 = sine_series(sig2, &c1, 6) - sine_series(sig1, &c1, 6);
        let b2 = sine_series(sig2, &c2, 6) - sine_series(sig1, &c2, 6);
        let j12 = (a1m1 - a2m1) * sig12 + ((1.0 + a1m1) * b1 - (1.0 + a2m1) * b2);
        let m12b =
            self.dn2 * (sig1.1 * sig2.0) - self.dn1 * (sig1.0 * sig2.1) - sig1.1 * sig2.1 * j12;
        ((1.0 + a1m1) * (sig12 + b1), m12b)
    }
}

/// Exact for multiples of 90 degrees, unlike the sine and cosine of the same angle in radians.
fn sin_cos_degrees(degrees: f64) -> (f64, f64) {
    let quarters = (degrees / 90.0).round();
    let (sin, cos) = (degrees - 90.0 * quarters).to_radians().sin_cos();
    match (quarters as i32).rem_euclid(4) {
        0 => (sin, cos),
        1 => (cos, -sin),
        2 => (-sin, -cos),
        _ => (-cos, sin),
    }
}

fn normalized(sin: f64, cos: f64) -> (f64, f64) {
    let length = sin.hypot(cos);
    (sin / length, cos / length)
}

/// From angle 1 to angle 2, which is not negative.
fn angle_between(sin1: f64, cos1: f64, sin2: f64, cos2: f64) -> f64 {
    let sin = (cos1 * sin2 - sin1 * cos2).max(0.0);
    sin.atan2(cos1 * cos2 + sin1 * sin2)
}

fn expansion_parameter(k2: f64) -> f64 {
    k2 / (2.0 * (1.0 + (1.0 + k2).sqrt()) + k2)
}

fn polynomial(coefficients: &[f64], x: f64) -> f64 {
    coefficients.iter().fold(0.0, |sum, c| sum * x + c)
}

/// The last item of the row is the divisor.
fn divided_polynomial(row: &[f64], x: f64) -> f64 {
    match row {
        [coefficients @ .., divisor] => polynomial(coefficients, x) / divisor,
        [] => 0.0,
    }
}

/// Item `l` is `eps` to the power `l`, times row `l` as a polynomial of the square of `eps`.
fn powers_series(eps: f64, rows: [&[f64]; 6]) -> Series {
    let mut series = [0.0; 7];
    let mut power = eps;
    for (item, row) in series[1..].iter_mut().zip(rows) {
        *item = power * divided_polynomial(row, eps * eps);
        power *= eps;
    }
    series
}

fn a3(eps: f64) -> f64 {
    polynomial(&COEFFICIENTS.a3, eps)
}

fn c3(eps: f64) -> Series {
    let mut series = [0.0; 7];
    let mut rest = &COEFFICIENTS.c3[..];
    let mut power = eps;
    for (l, item) in series.iter_mut().enumerate().skip(1).take(5) {
        let (row, others) = rest.split_at(6 - l);
        *item = power * polynomial(row, eps);
        power *= eps;
        rest = others;
    }
    series
}

/// The sum of `series[l] * sin(2 * l * x)` for `l` from 1 to `n`, by Clenshaw's method.
fn sine_series((sin, cos): (f64, f64), series: &Series, n: usize) -> f64 {
    let ar = 2.0 * (cos - sin) * (cos + sin);
    let (mut y0, mut y1) = (0.0, 0.0);
    for c in series[1..=n].iter().rev() {
        (y0, y1) = (ar * y0 - y1 + c, y0);
    }
    2.0 * sin * cos * y0
}

/// The positive root of `k^4 + 2k^3 - (x^2 + y^2 - 1)k^2 - 2y^2k - y^2 = 0`.
fn astroid(x: f64, y: f64) -> f64 {
    let (p, q) = (x * x, y * y);
    let r = (p + q - 1.0) / 6.0;
    if q == 0.0 && r <= 0.0 {
        return 0.0;
    }
    let s = p * q / 4.0;
    let (r2, r3) = (r * r, r * r * r);
    let discriminant = s * (s + 2.0 * r3);
    let mut u = r;
    if discriminant >= 0.0 {
        let t3 = s + r3;
        let t = (t3 + discriminant.sqrt().copysign(t3)).cbrt();
        u += t + if t == 0.0 { 0.0 } else { r2 / t };
    } else {
        let angle = (-discriminant).sqrt().atan2(-(s + r3));
        u += 2.0 * r * (angle / 3.0).cos();
    }
    let v = (u * u + q).sqrt();
    let uv = if u < 0.0 { q / (v - u) } else { u + v };
    let w = (uv - q) / (2.0 * v);
    uv / ((uv + w * w).sqrt() + w)
}
