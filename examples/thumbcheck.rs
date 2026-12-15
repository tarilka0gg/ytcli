fn main() {
    let a: Vec<String> = std::env::args().collect();
    let img = image::open(&a[1]).unwrap().to_rgba8();
    let cell = (a[3].parse().unwrap(), a[4].parse().unwrap());
    for name in ["image", "over-mini", "half"] {
        let style = underlay::Style::from_name(name).unwrap();
        let mut opts = underlay::Options::new(36, 10, cell);
        opts.max_layer_pixels = 8_000_000;
        let f = underlay::render(&img, style, &opts);
        if let Some(l) = &f.layer {
            l.save(format!("{}/{name}.png", a[2])).unwrap();
            println!("{name}: layer {}x{}", l.width(), l.height());
        } else {
            println!("{name}: text only");
        }
    }
}
