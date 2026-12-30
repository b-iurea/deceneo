#![allow(clippy::unwrap_used, clippy::expect_used)]

use deceneo_proto::MacAddr;

#[test]
fn mac_parses_and_displays_lowercase_colon_form() {
    let mac: MacAddr = "AA:bb:0c:Dd:ee:0F".parse().unwrap();
    assert_eq!(mac, MacAddr([0xaa, 0xbb, 0x0c, 0xdd, 0xee, 0x0f]));
    assert_eq!(mac.to_string(), "aa:bb:0c:dd:ee:0f");
}

#[test]
fn mac_rejects_other_shapes() {
    for bad in [
        "",
        "aa:bb:cc:dd:ee",
        "aa:bb:cc:dd:ee:ff:00",
        "aa-bb-cc-dd-ee-ff",
        "aabbccddeeff",
        "aa:bb:cc:dd:ee:fg",
        "a:b:c:d:e:f",
        "aaa:bb:cc:dd:ee:ff",
        " aa:bb:cc:dd:ee:ff",
        "aa:bb:cc:dd:ee:ff\n",
        "+a:bb:cc:dd:ee:ff",
    ] {
        assert!(bad.parse::<MacAddr>().is_err(), "accepted {bad:?}");
    }
}

#[test]
fn mac_serde_uses_the_string_form() {
    let mac = MacAddr([0, 1, 2, 0xab, 0xcd, 0xef]);
    let json = serde_json::to_string(&mac).unwrap();
    assert_eq!(json, r#""00:01:02:ab:cd:ef""#);
    assert_eq!(serde_json::from_str::<MacAddr>(&json).unwrap(), mac);
    assert!(serde_json::from_str::<MacAddr>(r#""00:01:02:ab:cd""#).is_err());
    assert!(serde_json::from_str::<MacAddr>("[0,1,2,3,4,5]").is_err());
}
