fn main() {
    let a: Vec<String> = std::env::args().collect();
    let img = image::open(&a[1]).unwrap().to_rgba8();
    let (cw, ch): (u16, u16) = (a[3].parse().unwrap(), a[4].parse().unwrap());
    for k in [1u16, 2] {
        let opts = underlay::Options::new(36 * k, 10 * k, (cw / k, ch / k));
        let f = underlay::render(&img, underlay::Style::Mini, &opts);
        let l = f.layer.unwrap();
        l.save(format!("{}/mini{k}.png", a[2])).unwrap();
        println!("x{k}: {}x{}", l.width(), l.height());
    }
}
