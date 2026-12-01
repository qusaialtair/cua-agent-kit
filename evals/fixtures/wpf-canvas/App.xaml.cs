using System.Windows;

namespace WpfCanvasEval;

public partial class App : Application
{
    protected override void OnStartup(StartupEventArgs e)
    {
        // The eval workstation can run near its GPU memory limit. WPF hardware
        // composition then produces a blank client area even though input and
        // windowing still work, which is irrelevant to the input contract this
        // fixture measures. Software composition keeps the visual oracle stable.
        System.Windows.Media.RenderOptions.ProcessRenderMode = System.Windows.Interop.RenderMode.SoftwareOnly;
        base.OnStartup(e);
    }
}
