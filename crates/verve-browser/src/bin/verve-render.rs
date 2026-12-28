use std::io::{self, Read};
use verve_browser::headless::{Source, render};

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    #[cfg(feature = "png-output")]
    let usage = "usage: verve-render <URL|-> <output.png>";
    #[cfg(not(feature = "png-output"))]
    let usage = "usage: verve-render <URL|->";
    let input = args.next().ok_or(usage)?;
    #[cfg(feature = "png-output")]
    let output = args.next().ok_or(usage)?;
    if args.next().is_some() {
        return Err(usage.into());
    }
    let mut html = String::new();
    let source = if input == "-" {
        io::stdin()
            .read_to_string(&mut html)
            .map_err(|error| error.to_string())?;
        Source::Html {
            base: "about:blank",
            html: &html,
        }
    } else {
        Source::Address(&input)
    };
    let frame = render(source)?;
    #[cfg(feature = "png-output")]
    std::fs::write(output, frame.png).map_err(|error| error.to_string())?;
    println!("title={:?} items={}", frame.title, frame.list.items.len());
    Ok(())
}
