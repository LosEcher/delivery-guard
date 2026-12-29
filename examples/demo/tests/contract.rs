use demo::add;

#[test]
fn public_contract_holds() {
    assert_eq!(add(40, 2), 42);
}
