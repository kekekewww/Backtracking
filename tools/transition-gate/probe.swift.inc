
@main
enum ValidationProbe {
    static func main() throws {
        let args = CommandLine.arguments
        let json = try Data(contentsOf: URL(fileURLWithPath: args[1]))
        let sig = try Data(contentsOf: URL(fileURLWithPath: args[2]))
        let newKey = args[3], oldKey = args[4]
        let manifest = try UpdateManifest.verify(json, signature: sig, publicKey: newKey)
        try manifest.verifyArchive(URL(fileURLWithPath: args[5]))
        do {
            _ = try UpdateManifest.verify(json, signature: sig, publicKey: oldKey)
        } catch UpdateFailure.invalidSignature {
            print("PASS old verifier rejected final 0.2.3 bytes with old embedded key; positive control passed")
            return
        }
        throw NSError(domain:"Foreign signature accepted", code:1)
    }
}
