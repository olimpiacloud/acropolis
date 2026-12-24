const github = "https://github.com/olimpiacloud/layerpack";
const olimpia = "https://olimpia.dev";

type Link = { label: string; href: string };
type Entry = Link & { hint: string };

export type Site = {
  home: string;
  nav: string;
  menu: string;
  sections: string;
  language: string;
  theme: string;
  groups: { label: string; entries: Entry[] }[];
  links: Link[];
  secondary: Link;
  primary: Link;
  tagline: string;
  region: { city: string; title: string };
  columns: { label: string; links: Link[] }[];
};

export const sites: Record<"en" | "es", Site> = {
  en: {
    home: "/",
    nav: "Main",
    menu: "Open menu",
    sections: "Sections",
    language: "Language",
    theme: "Toggle theme",
    groups: [
      {
        label: "Docs",
        entries: [
          { label: "Introduction", hint: "What it does and what it supports.", href: "/introduction" },
          { label: "Install", hint: "The binary, its signature and a first image.", href: "/install" },
          { label: "How it works", hint: "From the plan to the image.", href: "/how-it-works" },
          { label: "Usage", hint: "Build, push, variables and caches.", href: "/usage" },
          {
            label: "Configuration",
            hint: "Change what is detected, with a file or variables.",
            href: "/configuration",
          },
          { label: "Production", hint: "In CI or inside a platform.", href: "/production" },
          { label: "Security", hint: "What is verified and how a build is isolated.", href: "/security" },
          { label: "Agents", hint: "Commands and prompts for coding agents.", href: "/agents" },
          { label: "Compatibility", hint: "The tests of other builders, on every change.", href: "/compatibility" },
          { label: "CLI", hint: "Every command, flag, event and exit code.", href: "/cli" },
        ],
      },
    ],
    links: [
      { label: "Benchmarks", href: "/benchmarks" },
      { label: "Changelog", href: "/changelog" },
    ],
    secondary: { label: "GitHub", href: github },
    primary: { label: "Install", href: "/install" },
    tagline: "Turns an app's source code into a container image, with no Dockerfile and no daemon. Made by Olimpia.",
    region: { city: "Buenos Aires, Argentina", title: "Made in Buenos Aires, Argentina" },
    columns: [
      {
        label: "Docs",
        links: [
          { label: "Introduction", href: "/introduction" },
          { label: "Install", href: "/install" },
          { label: "How it works", href: "/how-it-works" },
          { label: "Usage", href: "/usage" },
          { label: "Configuration", href: "/configuration" },
          { label: "Production", href: "/production" },
          { label: "CLI", href: "/cli" },
        ],
      },
      {
        label: "Project",
        links: [
          { label: "Changelog", href: "/changelog" },
          { label: "Benchmarks", href: "/benchmarks" },
          { label: "Compatibility", href: "/compatibility" },
          { label: "Security", href: "/security" },
          { label: "Contributing", href: "/contributing" },
          { label: "GitHub", href: github },
        ],
      },
      {
        label: "Olimpia",
        links: [
          { label: "olimpia.dev", href: `${olimpia}/en` },
          { label: "Documentation", href: "https://docs.olimpia.dev/en" },
          { label: "Service status", href: "https://status.olimpia.dev" },
          { label: "hola@olimpia.dev", href: "mailto:hola@olimpia.dev" },
        ],
      },
    ],
  },
  es: {
    home: "/es",
    nav: "Principal",
    menu: "Abrir menú",
    sections: "Secciones",
    language: "Idioma",
    theme: "Cambiar tema",
    groups: [
      {
        label: "Docs",
        entries: [
          { label: "Introducción", hint: "Qué hace y qué soporta.", href: "/es/introduction" },
          { label: "Instalar", hint: "El binario, su firma y una primera imagen.", href: "/es/install" },
          { label: "Cómo funciona", hint: "Del plan a la imagen.", href: "/es/how-it-works" },
          { label: "Uso", hint: "Construir, subir, variables y cachés.", href: "/es/usage" },
          {
            label: "Configuración",
            hint: "Cambia lo que se detecta, con un archivo o variables.",
            href: "/es/configuration",
          },
          { label: "Producción", hint: "En CI o dentro de una plataforma.", href: "/es/production" },
          { label: "Seguridad", hint: "Qué se comprueba y cómo se aísla un build.", href: "/es/security" },
          { label: "Agentes", hint: "Comandos y prompts para agentes de código.", href: "/es/agents" },
          {
            label: "Compatibilidad",
            hint: "Las pruebas de otros builders, en cada cambio.",
            href: "/es/compatibility",
          },
          { label: "CLI", hint: "Comandos, opciones, eventos y códigos de salida.", href: "/es/cli" },
        ],
      },
    ],
    links: [
      { label: "Benchmarks", href: "/es/benchmarks" },
      { label: "Novedades", href: "/es/changelog" },
    ],
    secondary: { label: "GitHub", href: github },
    primary: { label: "Instalar", href: "/es/install" },
    tagline:
      "Convierte el código de una app en una imagen de contenedor, sin Dockerfile y sin daemon. Hecho por Olimpia.",
    region: { city: "Buenos Aires, Argentina", title: "Hecho en Buenos Aires, Argentina" },
    columns: [
      {
        label: "Docs",
        links: [
          { label: "Introducción", href: "/es/introduction" },
          { label: "Instalar", href: "/es/install" },
          { label: "Cómo funciona", href: "/es/how-it-works" },
          { label: "Uso", href: "/es/usage" },
          { label: "Configuración", href: "/es/configuration" },
          { label: "Producción", href: "/es/production" },
          { label: "CLI", href: "/es/cli" },
        ],
      },
      {
        label: "Proyecto",
        links: [
          { label: "Novedades", href: "/es/changelog" },
          { label: "Benchmarks", href: "/es/benchmarks" },
          { label: "Compatibilidad", href: "/es/compatibility" },
          { label: "Seguridad", href: "/es/security" },
          { label: "Contribuir", href: "/es/contributing" },
          { label: "GitHub", href: github },
        ],
      },
      {
        label: "Olimpia",
        links: [
          { label: "olimpia.dev", href: olimpia },
          { label: "Documentación", href: "https://docs.olimpia.dev" },
          { label: "Estado del servicio", href: "https://status.olimpia.dev" },
          { label: "hola@olimpia.dev", href: "mailto:hola@olimpia.dev" },
        ],
      },
    ],
  },
};

export const siteFor = (locale?: string) => sites[locale === "es" ? "es" : "en"];
