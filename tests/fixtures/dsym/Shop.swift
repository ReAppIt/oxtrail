public enum Shop {
    @inline(never)
    public static func checkOut(_ cents: Int) -> Int {
        return pay(amount: cents, for: 3) + Int(fee(Int32(cents))) + Int(legacyFee())
    }

    @inline(never)
    static func pay(amount: Int, for item: Int) -> Int {
        return amount &* item &+ 1
    }
}

@_silgen_name("fee") func fee(_ cents: Int32) -> Int32
@_silgen_name("legacyFee") func legacyFee() -> Int32

print(Shop.checkOut(Int(CommandLine.argc)))
