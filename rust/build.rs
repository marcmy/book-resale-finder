fn main() {
    println!("cargo:rerun-if-changed=assets/deal-finder.ico");
    #[cfg(windows)]
    {
        let mut resource = winresource::WindowsResource::new();
        resource
            .set_icon("assets/deal-finder.ico")
            .set("ProductName", "Ebay Deal Finder")
            .set("FileDescription", "Ebay Deal Finder")
            .set("OriginalFilename", "EbayDealFinder.exe");
        resource
            .compile()
            .expect("embed Windows app icon and metadata");
    }
}
