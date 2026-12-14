//! A `host` written in Unicode matches the ASCII form clients send.

mod util;

use http_body_util::Empty;
use hyper::{Request, StatusCode};
use rxh_test_util::free_address;

#[tokio::test]
async fn a_unicode_host_matches_its_punycode_form() {
    let books = util::backend("books").await;
    let address = free_address();
    let addresses = util::spawn(&format!(
        "[[server]]\nlisten = \"{address}\"\nhost = [\"Bücher.example\", \"*.bücher.example\"]\n\
         forward = \"{books}\"\n"
    ));
    let get = async |host: &str| {
        let request = Request::get("/").header("host", host);
        let (status, _, body) = util::send(addresses[0], request.body(Empty::new()).unwrap()).await;
        (status, body)
    };
    for host in [
        "xn--bcher-kva.example",
        "XN--BCHER-KVA.EXAMPLE:80",
        "www.xn--bcher-kva.example",
    ] {
        let (status, body) = get(host).await;
        assert_eq!(status, StatusCode::OK, "{host}");
        assert_eq!(&body[..], b"books", "{host}");
    }
    let (status, _) = get("bucher.example").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
