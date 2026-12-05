//! Icône du programme : un écran bleu et un pointeur blanc, dessinés à la taille voulue plutôt que
//! lus d'un fichier. Sert aux fenêtres et, à la compilation pour Windows (`build.rs`), au fichier
//! de l'exécutable.

/// Formes, de la plus basse à la plus haute, sur une grille de 64 × 64.
const SHAPES: [(Shape, [u8; 3]); 5] = [
    (Shape::Rect(4.0, 8.0, 60.0, 46.0), FRAME),
    (Shape::Rect(8.0, 12.0, 56.0, 42.0), SCREEN),
    (Shape::Rect(28.0, 46.0, 36.0, 53.0), FRAME),
    (Shape::Rect(18.0, 53.0, 46.0, 57.0), FRAME),
    // Pointeur : triangle rectangle, pointe en haut à gauche.
    (Shape::Pointer(24.0, 17.0, 12.0, 18.0), POINTER),
];
const GRID: f32 = 64.0;
const FRAME: [u8; 3] = [0x3a, 0x3f, 0x47];
const SCREEN: [u8; 3] = [0x2f, 0x80, 0xed];
const POINTER: [u8; 3] = [0xff, 0xff, 0xff];

enum Shape {
    /// Gauche, haut, droite, bas.
    Rect(f32, f32, f32, f32),
    /// Pointe (gauche, haut), largeur de la base, hauteur.
    Pointer(f32, f32, f32, f32),
}

impl Shape {
    fn contains(&self, x: f32, y: f32) -> bool {
        match *self {
            Shape::Rect(left, top, right, bottom) => (left..right).contains(&x) && (top..bottom).contains(&y),
            Shape::Pointer(left, top, width, height) => {
                (top..top + height).contains(&y) && x >= left && x < left + (y - top) * width / height
            }
        }
    }
}

/// Points mesurés par pixel et par côté : bords lissés aux petites tailles.
const SAMPLES: usize = 4;

/// Image carrée de `size` pixels, en RGBA (alpha non prémultiplié).
pub fn rgba(size: usize) -> Vec<u8> {
    let mut image = Vec::with_capacity(size * size * 4);
    for row in 0..size {
        for col in 0..size {
            // Somme des couleurs des points couverts, et leur nombre.
            let (mut sum, mut covered) = ([0u32; 3], 0u32);
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let at = |pixel: usize, sample: usize| {
                        (pixel as f32 + (sample as f32 + 0.5) / SAMPLES as f32) * GRID / size as f32
                    };
                    let (x, y) = (at(col, sx), at(row, sy));
                    if let Some((_, color)) = SHAPES.iter().rev().find(|(shape, _)| shape.contains(x, y)) {
                        for (s, c) in sum.iter_mut().zip(color) {
                            *s += u32::from(*c);
                        }
                        covered += 1;
                    }
                }
            }
            let average = |s: u32| s.checked_div(covered).unwrap_or(0) as u8;
            let alpha = covered * 255 / (SAMPLES * SAMPLES) as u32;
            image.extend([average(sum[0]), average(sum[1]), average(sum[2]), alpha as u8]);
        }
    }
    image
}

#[cfg(test)]
mod tests {
    #[test]
    fn rgba() {
        let image = super::rgba(64);
        let pixel = |x: usize, y: usize| &image[(y * 64 + x) * 4..][..4];
        assert_eq!(image.len(), 64 * 64 * 4);
        assert_eq!(pixel(0, 0), [0, 0, 0, 0]);
        assert_eq!(pixel(5, 9), [0x3a, 0x3f, 0x47, 0xff]);
        assert_eq!(pixel(10, 14), [0x2f, 0x80, 0xed, 0xff]);
        assert_eq!(pixel(25, 33), [0xff, 0xff, 0xff, 0xff]);
        assert_eq!(super::rgba(16).len(), 16 * 16 * 4);
    }
}
