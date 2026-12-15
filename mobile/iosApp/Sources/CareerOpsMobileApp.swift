import SwiftUI
import Shared

@main
struct CareerOpsMobileApp: App {
    var body: some Scene {
        WindowGroup {
            CareerOpsRootView()
                .ignoresSafeArea()
        }
    }
}

private struct CareerOpsRootView: UIViewControllerRepresentable {
    func makeUIViewController(context: Context) -> UIViewController {
        MainViewControllerKt.MainViewController()
    }

    func updateUIViewController(_ uiViewController: UIViewController, context: Context) {}
}
