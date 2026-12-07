import Foundation
import AppKit

// A background LaunchServices application with LSFileQuarantineEnabled.
// Read the token from the job environment only for the public Actions artifact API.
private final class Redirects: NSObject, URLSessionTaskDelegate {
    func urlSession(_ session: URLSession, task: URLSessionTask,
                    willPerformHTTPRedirection response: HTTPURLResponse,
                    newRequest request: URLRequest,
                    completionHandler: @escaping (URLRequest?) -> Void) {
        guard request.url?.scheme == "https" else { completionHandler(nil); return }
        var next = request
        if request.url?.host != "api.github.com" {
            next.setValue(nil, forHTTPHeaderField: "Authorization")
        }
        completionHandler(next)
    }
}

@main
struct Download {
    static func main() async throws {
        let args = CommandLine.arguments
        let environment = ProcessInfo.processInfo.environment
        if Bundle.main.bundleIdentifier != "org.backtracking.validation.download" {
            let config = NSWorkspace.OpenConfiguration()
            config.createsNewApplicationInstance = true
            config.activates = false
            config.arguments = Array(args.dropFirst(2))
            config.environment = environment.filter { $0.key == "GH_TOKEN" }
            let app = try await NSWorkspace.shared.openApplication(
                at: URL(fileURLWithPath: args[1]), configuration: config)
            let output = URL(fileURLWithPath: args[3])
            for _ in 0..<240 {
                if FileManager.default.fileExists(atPath: output.path) { return }
                if app.isTerminated { break }
                try await Task.sleep(nanoseconds: 500_000_000)
            }
            throw NSError(domain:"ValidationDownload", code:1)
        }
        let url = URL(string:args[1])!
        var request = URLRequest(url:url)
        request.setValue("Backtracking-Validation", forHTTPHeaderField:"User-Agent")
        if url.host == "api.github.com" {
            request.setValue("Bearer " + (environment["GH_TOKEN"] ?? ""), forHTTPHeaderField:"Authorization")
            request.setValue("application/vnd.github+json", forHTTPHeaderField:"Accept")
        }
        let session = URLSession(configuration:.ephemeral, delegate:Redirects(), delegateQueue:nil)
        let (file,response) = try await session.download(for:request)
        guard (response as? HTTPURLResponse)?.statusCode == 200 else {
            throw NSError(domain:"ValidationHTTP",code:2)
        }
        try FileManager.default.moveItem(at:file,to:URL(fileURLWithPath:args[2]))
    }
}
