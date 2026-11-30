using System;
using System.Collections.Generic;
using System.Linq;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Media;
using System.Windows.Shapes;
using TurboCache.Wpf.Models;

namespace TurboCache.Wpf.Controls
{
    /// <summary>
    /// 原生高性能 WPF 实时监控折线图（绘制近 60 秒读吞吐、写吞吐与缓存命中率趋势）
    /// </summary>
    public class LiveChartControl : Canvas
    {
        private List<ThroughputSample> _samples = new List<ThroughputSample>();

        public LiveChartControl()
        {
            ClipToBounds = true;
            Background = new SolidColorBrush(Color.FromRgb(250, 252, 255));
            SizeChanged += (_, __) => Redraw();
        }

        public void SetSamples(List<ThroughputSample> samples)
        {
            _samples = samples ?? new List<ThroughputSample>();
            Redraw();
        }

        private void Redraw()
        {
            Children.Clear();
            double w = ActualWidth;
            double h = ActualHeight;
            if (w < 40 || h < 40) return;

            double padL = 42, padR = 42, padT = 14, padB = 20;
            double plotW = w - padL - padR;
            double plotH = h - padT - padB;
            if (plotW <= 10 || plotH <= 10) return;

            // 网格线
            var gridBrush = new SolidColorBrush(Color.FromRgb(230, 236, 244));
            for (int i = 0; i <= 4; i++)
            {
                double y = padT + plotH * i / 4.0;
                Children.Add(new Line
                {
                    X1 = padL,
                    X2 = padL + plotW,
                    Y1 = y,
                    Y2 = y,
                    Stroke = gridBrush,
                    StrokeThickness = 1
                });
            }

            if (_samples.Count < 2)
            {
                var emptyText = new TextBlock
                {
                    Text = "等待实时 I/O 采样数据（可点击顶部“施加演示负载”立即观察曲线）",
                    Foreground = new SolidColorBrush(Color.FromRgb(120, 136, 156)),
                    FontSize = 12
                };
                SetLeft(emptyText, padL + 16);
                SetTop(emptyText, padT + plotH / 2 - 10);
                Children.Add(emptyText);
                return;
            }

            double maxMb = Math.Max(1.0, _samples.Max(s => Math.Max(s.read_mb_s, s.write_mb_s)) * 1.15);

            // 左右 Y 轴刻度标签
            for (int i = 0; i <= 2; i++)
            {
                double ratio = 1.0 - i / 2.0;
                double y = padT + plotH * i / 2.0 - 7;
                var leftLbl = new TextBlock
                {
                    Text = $"{maxMb * ratio:F1}",
                    FontSize = 10,
                    Foreground = new SolidColorBrush(Color.FromRgb(90, 107, 130))
                };
                SetLeft(leftLbl, 4);
                SetTop(leftLbl, y);
                Children.Add(leftLbl);

                var rightLbl = new TextBlock
                {
                    Text = $"{100 * ratio:F0}%",
                    FontSize = 10,
                    Foreground = new SolidColorBrush(Color.FromRgb(16, 137, 62))
                };
                SetLeft(rightLbl, padL + plotW + 6);
                SetTop(rightLbl, y);
                Children.Add(rightLbl);
            }

            var readPts = new PointCollection();
            var writePts = new PointCollection();
            var hitPts = new PointCollection();

            int count = _samples.Count;
            for (int i = 0; i < count; i++)
            {
                double x = padL + plotW * i / Math.Max(1, count - 1);
                var s = _samples[i];
                double yr = padT + plotH * (1.0 - Math.Min(1.0, s.read_mb_s / maxMb));
                double yw = padT + plotH * (1.0 - Math.Min(1.0, s.write_mb_s / maxMb));
                double yh = padT + plotH * (1.0 - Math.Min(1.0, s.hit_rate_percent / 100.0));
                readPts.Add(new Point(x, yr));
                writePts.Add(new Point(x, yw));
                hitPts.Add(new Point(x, yh));
            }

            // 读吞吐蓝线
            Children.Add(new Polyline
            {
                Points = readPts,
                Stroke = new SolidColorBrush(Color.FromRgb(15, 108, 189)),
                StrokeThickness = 2
            });

            // 写吞吐橙线
            Children.Add(new Polyline
            {
                Points = writePts,
                Stroke = new SolidColorBrush(Color.FromRgb(217, 119, 6)),
                StrokeThickness = 2
            });

            // 命中率绿虚线
            Children.Add(new Polyline
            {
                Points = hitPts,
                Stroke = new SolidColorBrush(Color.FromRgb(16, 137, 62)),
                StrokeThickness = 1.8,
                StrokeDashArray = new DoubleCollection { 4, 2 }
            });
        }
    }
}
