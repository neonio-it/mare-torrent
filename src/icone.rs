//! O ícone do Maré, desenhado em código: quadrado azul arredondado com duas ondas.

/// Pixels RGBA de um ícone quadrado e o tamanho do lado.
pub fn rgba(lado: u32) -> (Vec<u8>, u32) {
    let n = lado as usize;
    let mut rgba = vec![0u8; n * n * 4];
    let bg = [0x4Cu8, 0x9E, 0xFF];
    let radius = n as f32 * 15.0 / 64.0;
    let waves = [(-0.16f32, 0.0f32), (0.12, 0.9)];
    for y in 0..n {
        for x in 0..n {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            // Cobertura do quadrado arredondado (com antisserrilhado simples).
            let dx = (radius - fx).max(fx - (n as f32 - radius)).max(0.0);
            let dy = (radius - fy).max(fy - (n as f32 - radius)).max(0.0);
            let d = (dx * dx + dy * dy).sqrt() - radius;
            let cover = (0.5 - d).clamp(0.0, 1.0);
            if cover <= 0.0 {
                continue;
            }
            // Ondas brancas.
            let w = n as f32;
            let mut wave = 0.0f32;
            let t = (fx / w - 0.18) / 0.64;
            if (0.0..=1.0).contains(&t) {
                for (dy_rel, phase) in waves {
                    let cy = w / 2.0 + w * dy_rel + (t * std::f32::consts::TAU + phase).sin() * w * 0.07;
                    let dist = (fy - cy).abs();
                    wave = wave.max((w * 0.045 + 0.5 - dist).clamp(0.0, 1.0));
                }
            }
            let i = (y * n + x) * 4;
            for c in 0..3 {
                rgba[i + c] = (bg[c] as f32 * (1.0 - wave) + 255.0 * wave) as u8;
            }
            rgba[i + 3] = (cover * 255.0) as u8;
        }
    }
    (rgba, lado)
}

/// O mesmo ícone como arquivo `.ico`, para o atalho do menu Iniciar.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn ico() -> Vec<u8> {
    const LADOS: [u32; 4] = [16, 32, 48, 64];
    let mut cabecalho: Vec<u8> = [0u16, 1, LADOS.len() as u16].iter().flat_map(|v| v.to_le_bytes()).collect();
    let mut imagens = Vec::new();
    for lado in LADOS {
        // Um BMP sem cabeçalho de arquivo: 32 bits, de baixo para cima, seguido da máscara (vazia).
        let (rgba, _) = rgba(lado);
        let mascara = (lado.div_ceil(32) * 4 * lado) as usize;
        let mut img = Vec::new();
        img.extend(40u32.to_le_bytes());
        img.extend(lado.to_le_bytes());
        img.extend((lado * 2).to_le_bytes());
        img.extend(1u16.to_le_bytes());
        img.extend(32u16.to_le_bytes());
        img.extend([0u8; 24]);
        for linha in rgba.chunks_exact(lado as usize * 4).rev() {
            for p in linha.chunks_exact(4) {
                img.extend([p[2], p[1], p[0], p[3]]);
            }
        }
        img.resize(img.len() + mascara, 0);

        let inicio = 6 + 16 * LADOS.len() + imagens.len();
        cabecalho.extend([lado as u8, lado as u8, 0, 0, 1, 0, 32, 0]);
        cabecalho.extend((img.len() as u32).to_le_bytes());
        cabecalho.extend((inicio as u32).to_le_bytes());
        imagens.extend(img);
    }
    cabecalho.extend(imagens);
    cabecalho
}
