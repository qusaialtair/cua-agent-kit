using System.Windows;
using System.Windows.Media;

namespace WpfCanvasEval;

public partial class MainWindow : Window
{
    public MainWindow()
    {
        InitializeComponent();
        Surface.DefaultDrawingAttributes.Color = Color.FromRgb(17, 17, 17);
        Surface.DefaultDrawingAttributes.Width = 3;
        Surface.DefaultDrawingAttributes.Height = 3;
    }
}
